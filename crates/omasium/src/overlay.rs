//! Browser-owned overlays (palette and dialog) and foldable chrome panels
//! (rail and inspector). Kept separate from the page surface so paint order
//! and top-down occlusion remain explicit.
use gpui::{Context, MouseButton, MouseDownEvent, Role, div, prelude::*, px, rgb, rgba};
use omasium::Route;
use omasium::geometry::{PageGeometry, PopupPlacement};
use omasium::pointer::{CursorKind, PointerButton};

use super::{Page, Shell, Theme};

pub const RAIL_WIDTH: f32 = 200.;
pub const INSPECTOR_WIDTH: f32 = 224.;

const LOCAL_PAGES: [(&str, Route); 4] = [
    ("Journal", Route::Journal),
    ("Draft", Route::Draft),
    ("Geometry", Route::Geometry),
    ("Controls", Route::Controls),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayKind {
    Palette,
    Dialog,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChromeState {
    pub rail_open: bool,
    pub inspector_open: bool,
    pub fullscreen: bool,
    pub overlay: Option<OverlayKind>,
    selected: usize,
}

impl ChromeState {
    pub fn open(&mut self, kind: OverlayKind) {
        self.overlay = Some(kind);
        self.selected = 0;
    }

    pub fn step(&mut self, reverse: bool) {
        let n = LOCAL_PAGES.len();
        self.selected = (self.selected + if reverse { n - 1 } else { 1 }) % n;
    }

    pub fn selection(&self) -> Route {
        LOCAL_PAGES[self.selected].1
    }
}

pub fn pointer_button(button: MouseButton) -> PointerButton {
    match button {
        MouseButton::Left => PointerButton::Left,
        MouseButton::Middle => PointerButton::Middle,
        MouseButton::Right => PointerButton::Right,
        MouseButton::Navigate(gpui::NavigationDirection::Back) => PointerButton::Back,
        MouseButton::Navigate(gpui::NavigationDirection::Forward) => PointerButton::Forward,
    }
}

pub fn render_rail(active: Page, theme: &Theme, cx: &Context<Shell>) -> impl IntoElement + use<> {
    let items = LOCAL_PAGES
        .into_iter()
        .map(|(label, route)| (label, Page::Web(route)))
        .chain([("Window details", Page::About)]);
    div()
        .id("browser-rail")
        .w(px(RAIL_WIDTH))
        .h_full()
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(6.))
        .p(px(10.))
        .bg(rgb(theme.field))
        .border_r_1()
        .border_color(rgb(theme.border))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .pb(px(6.))
                .border_b_1()
                .border_color(rgb(theme.border))
                .child(div().text_color(rgb(theme.secondary)).child("Local pages"))
                .child(
                    div()
                        .id("rail-close")
                        .role(Role::Button)
                        .aria_label("Close rail")
                        .cursor_pointer()
                        .px(px(6.))
                        .text_color(rgb(theme.secondary))
                        .hover(|s| s.bg(rgb(theme.selection)))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_rail(window, cx);
                        }))
                        .child("×"),
                ),
        )
        .children(items.map(|(label, target)| {
            let current = active == target;
            div()
                .id(label)
                .role(Role::Button)
                .aria_label(label)
                .cursor_pointer()
                .px(px(8.))
                .py(px(6.))
                .bg(rgb(if current {
                    theme.selection
                } else {
                    theme.field
                }))
                .text_color(rgb(if current {
                    theme.foreground
                } else {
                    theme.secondary
                }))
                .hover(|s| s.bg(rgb(theme.selection)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.show(target, window, cx);
                }))
                .child(label)
        }))
}

pub fn render_inspector(
    geometry: PageGeometry,
    popup: Option<PopupPlacement>,
    cursor: CursorKind,
    captured: bool,
    document: u64,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let bounds = geometry.snapped;
    let popup_text = match popup {
        Some(p) => format!(
            "{},{} {}×{} (shift {},{})",
            p.drawn_rect.x,
            p.drawn_rect.y,
            p.drawn_rect.width,
            p.drawn_rect.height,
            p.shift_x,
            p.shift_y
        ),
        None => "Hidden".into(),
    };
    let rows = [
        ("Document", document.to_string()),
        (
            "Page",
            format!(
                "{:.0},{:.0} {:.0}×{:.0} @ {}×",
                bounds.x, bounds.y, bounds.width, bounds.height, geometry.scale
            ),
        ),
        ("Revision", geometry.revision.to_string()),
        ("Popup", popup_text),
        ("Cursor", format!("{cursor:?}")),
        ("Capture", if captured { "Active" } else { "Idle" }.into()),
    ];
    div()
        .id("browser-inspector")
        .w(px(INSPECTOR_WIDTH))
        .h_full()
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(8.))
        .p(px(10.))
        .bg(rgb(theme.field))
        .border_l_1()
        .border_color(rgb(theme.border))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .pb(px(6.))
                .border_b_1()
                .border_color(rgb(theme.border))
                .child(div().text_color(rgb(theme.secondary)).child("Inspector"))
                .child(
                    div()
                        .id("inspector-close")
                        .role(Role::Button)
                        .aria_label("Close inspector")
                        .cursor_pointer()
                        .px(px(6.))
                        .text_color(rgb(theme.secondary))
                        .hover(|s| s.bg(rgb(theme.selection)))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_inspector(window, cx);
                        }))
                        .child("×"),
                ),
        )
        .children(rows.map(|(label, value)| {
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(div().text_color(rgb(theme.secondary)).child(label))
                .child(div().text_color(rgb(theme.foreground)).child(value))
        }))
}

/// Topmost Layer 1 overlay (Palette or Dialog). Uses `occlude()` plus explicit
/// pointer suppression so dismissing it never clicks through to the page.
pub fn render_overlay(
    kind: OverlayKind,
    selected: Route,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let title = match kind {
        OverlayKind::Palette => "Command palette",
        OverlayKind::Dialog => "Browser dialog",
    };
    let subtitle = match kind {
        OverlayKind::Palette => "↑ ↓ to choose · Enter to open",
        OverlayKind::Dialog => "Page input is paused while this dialog is open.",
    };
    let card = div()
        .id("browser-overlay-card")
        .role(Role::Dialog)
        .aria_label(title)
        .w(px(400.))
        .max_w(px(420.))
        .p(px(18.))
        .flex()
        .flex_col()
        .gap(px(12.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.accent))
        // Stop backdrop dismissal when interacting inside the card itself.
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
        .child(div().text_size(px(theme.size + 3.)).child(title))
        .child(div().text_color(rgb(theme.secondary)).child(subtitle))
        .when(kind == OverlayKind::Palette, |card| {
            card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .children(LOCAL_PAGES.map(|(label, route)| {
                        div()
                            .id(label)
                            .role(Role::Button)
                            .cursor_pointer()
                            .px(px(10.))
                            .py(px(6.))
                            .aria_label(label)
                            .bg(rgb(if selected == route {
                                theme.selection
                            } else {
                                theme.background
                            }))
                            .hover(|s| s.bg(rgb(theme.selection)))
                            .on_any_mouse_down(cx.listener(
                                move |this, event: &MouseDownEvent, window, cx| {
                                    cx.stop_propagation();
                                    if event.button != MouseButton::Left {
                                        return;
                                    }
                                    this.dismiss_overlay(
                                        Some(pointer_button(event.button)),
                                        window,
                                        cx,
                                    );
                                    this.show(Page::Web(route), window, cx);
                                },
                            ))
                            .child(label)
                    })),
            )
        })
        .child(
            div().flex().justify_end().gap(px(8.)).child(
                div()
                    .id("overlay-dismiss")
                    .role(Role::Button)
                    .aria_label("Dismiss overlay")
                    .cursor_pointer()
                    .px(px(12.))
                    .py(px(6.))
                    .bg(rgb(theme.selection))
                    .text_color(rgb(theme.foreground))
                    .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.dismiss_overlay(Some(pointer_button(event.button)), window, cx);
                    }))
                    .child("Dismiss · Esc"),
            ),
        );

    div()
        .id("browser-overlay-backdrop")
        .absolute()
        .inset_0()
        .occlude()
        .bg(rgba(0x00000088))
        .flex()
        .items_center()
        .justify_center()
        .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            this.dismiss_overlay(Some(pointer_button(event.button)), window, cx);
        }))
        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
        .on_mouse_move(|_, _, cx| cx.stop_propagation())
        .on_scroll(|_, _, cx| cx.stop_propagation())
        .on_pinch(|_, _, cx| cx.stop_propagation())
        .child(card)
}

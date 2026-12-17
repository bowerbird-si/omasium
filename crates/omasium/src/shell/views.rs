//! Browser-owned modal & floating overlays:
//! - Command / Search Palette (`Ctrl+K` / `⌕`)
//! - Accessible Page Details Dialog (`Ctrl+Shift+D` / Origin identity badge — preserves `a11y-smoke`)
//! - Unified Archive (`Ctrl+H` / `◷`) backed live by `omasium-store`
//! - Tab Overview Grid (`Ctrl+Shift+A` / `▦`)
//! - Frozen `Ctrl+Tab` MRU Switcher card

use gpui::accesskit::Action as A11yActionKind;
use gpui::{
    Context, FocusHandle, FontWeight, MouseButton, MouseDownEvent, Role, div, prelude::*, px, rgb,
    rgba,
};
use omasium::Route;
use omasium::pointer::PointerButton;
use omasium_core::TabId;

use crate::{Shell, Theme};

pub fn pointer_button(button: MouseButton) -> PointerButton {
    match button {
        MouseButton::Left => PointerButton::Left,
        MouseButton::Middle => PointerButton::Middle,
        MouseButton::Right => PointerButton::Right,
        MouseButton::Navigate(gpui::NavigationDirection::Back) => PointerButton::Back,
        MouseButton::Navigate(gpui::NavigationDirection::Forward) => PointerButton::Forward,
    }
}

use super::cef_engine::{Page, ShellController};
use super::origin::{classify_origin, tab_display_label};

/// Local fixture pages kept in exact order for `Ctrl+K` keyboard palette navigation
/// (`scripts/input-smoke`: Down, Down, Return -> `omasium://geometry/`).
pub fn palette_local_pages() -> [(&'static str, Route); 4] {
    [
        ("Journal", Route::Journal),
        ("Draft", Route::Draft),
        ("Geometry", Route::Geometry),
        ("Controls", Route::Controls),
    ]
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArchiveScope {
    #[default]
    Visited,
    ReadingList,
    Saved,
    Notes,
    Downloads,
}

impl ArchiveScope {
    pub const ALL: [Self; 5] = [
        Self::Visited,
        Self::ReadingList,
        Self::Saved,
        Self::Notes,
        Self::Downloads,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Visited => "Visited",
            Self::ReadingList => "Reading list",
            Self::Saved => "Saved",
            Self::Notes => "Notes",
            Self::Downloads => "Downloads",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayKind {
    Palette,
    Dialog,
    Archive,
    TabOverview,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShellChromeState {
    pub right_panel_open: bool,
    pub fullscreen: bool,
    pub fullscreen_bar_revealed: bool,
    pub overlay: Option<OverlayKind>,
    pub archive_scope: ArchiveScope,
    palette_selected: usize,
}

impl ShellChromeState {
    pub fn open_overlay(&mut self, kind: OverlayKind) {
        self.overlay = Some(kind);
        self.palette_selected = 0;
    }

    pub fn step_palette(&mut self, reverse: bool) {
        const COUNT: usize = 4;
        self.palette_selected =
            (self.palette_selected + if reverse { COUNT - 1 } else { 1 }) % COUNT;
    }

    #[must_use]
    pub fn palette_selection(&self) -> Route {
        match self.palette_selected {
            0 => Route::Journal,
            1 => Route::Draft,
            2 => Route::Geometry,
            _ => Route::Controls,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_overlay(
    kind: OverlayKind,
    chrome: &ShellChromeState,
    controller: &ShellController,
    committed_address: &str,
    document: u64,
    a11y_nodes: usize,
    dialog_close_focus: &FocusHandle,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let card = match kind {
        OverlayKind::Palette => {
            render_palette_card(chrome, controller, theme, cx).into_any_element()
        }
        OverlayKind::Dialog => render_dialog_card(
            committed_address,
            document,
            a11y_nodes,
            dialog_close_focus,
            theme,
            cx,
        )
        .into_any_element(),
        OverlayKind::Archive => {
            render_archive_card(chrome.archive_scope, controller, theme, cx).into_any_element()
        }
        OverlayKind::TabOverview => render_overview_card(controller, theme, cx).into_any_element(),
    };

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

fn modal_shell(
    id: &'static str,
    title: &'static str,
    width: f32,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .role(Role::Dialog)
        .aria_label(title)
        .a11y_synthetic_children(|builder| {
            builder.parent_node().set_modal();
        })
        .w(px(width))
        .max_w(px(width + 40.))
        .p(px(16.))
        .rounded(px(8.))
        .flex()
        .flex_col()
        .gap(px(10.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.accent))
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
}

fn render_palette_card(
    chrome: &ShellChromeState,
    controller: &ShellController,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let selected = chrome.palette_selection();
    let dismiss_entity = cx.entity().downgrade();
    let open_tabs: Vec<(TabId, String, String)> = controller
        .state()
        .window(controller.window_id())
        .map(|w| {
            w.tabs
                .iter()
                .filter_map(|&tid| {
                    let tab = controller.tab(tid)?;
                    Some((
                        tid,
                        tab_display_label(&tab.title, &tab.current_url),
                        classify_origin(&tab.current_url).host,
                    ))
                })
                .collect()
        })
        .unwrap_or_default();

    modal_shell("browser-overlay-card", "Command palette", 420., theme)
        .child(
            div()
                .id("browser-overlay-heading")
                .role(Role::Heading)
                .aria_label("Command palette")
                .text_size(px(theme.size + 3.))
                .font_weight(FontWeight::SEMIBOLD)
                .child("Command palette"),
        )
        .child(
            div()
                .text_color(rgb(theme.secondary))
                .child("↑ ↓ to choose · Enter to open · Esc to dismiss"),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .children(palette_local_pages().into_iter().map(|(label, route)| {
                    let is_selected = selected == route;
                    div()
                        .id(label)
                        .role(Role::Button)
                        .cursor_pointer()
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(4.))
                        .aria_label(label)
                        .bg(rgb(if is_selected {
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
                                this.navigate_to(Page::Web(route.clone()), window, cx);
                            },
                        ))
                        .child(label)
                })),
        )
        .when(open_tabs.len() > 1, |card| {
            card.child(
                div()
                    .pt(px(6.))
                    .border_t_1()
                    .border_color(rgb(theme.border))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(rgb(theme.secondary))
                            .child("Switch to open tab"),
                    )
                    .children(
                        open_tabs
                            .into_iter()
                            .enumerate()
                            .map(|(i, (tid, title, host))| {
                                div()
                                    .id(("palette-tab", i))
                                    .role(Role::Button)
                                    .cursor_pointer()
                                    .px(px(8.))
                                    .py(px(4.))
                                    .rounded(px(4.))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.))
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
                                            this.activate_tab_by_id(tid, window, cx);
                                        },
                                    ))
                                    .child(div().flex_1().min_w_0().truncate().child(title))
                                    .child(
                                        div()
                                            .text_size(px(10.))
                                            .text_color(rgb(theme.secondary))
                                            .child(host),
                                    )
                            }),
                    ),
            )
        })
        .child(
            div().flex().justify_end().child(
                div()
                    .id("overlay-dismiss")
                    .role(Role::Button)
                    .aria_label("Dismiss overlay")
                    .cursor_pointer()
                    .px(px(12.))
                    .py(px(6.))
                    .rounded(px(4.))
                    .bg(rgb(theme.selection))
                    .text_color(rgb(theme.foreground))
                    .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.dismiss_overlay(Some(pointer_button(event.button)), window, cx);
                    }))
                    .on_a11y_action(A11yActionKind::Click, move |_, window, cx| {
                        let _ = dismiss_entity
                            .update(cx, |this, cx| this.dismiss_overlay(None, window, cx));
                    })
                    .child("Dismiss · Esc"),
            ),
        )
}

fn render_dialog_card(
    address: &str,
    document: u64,
    a11y_nodes: usize,
    dialog_close_focus: &FocusHandle,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let origin = classify_origin(address);
    let dismiss_entity = cx.entity().downgrade();
    modal_shell("browser-dialog", "Page details", 400., theme)
        .child(
            div()
                .id("browser-overlay-heading")
                .role(Role::Heading)
                .aria_label("Page details")
                .text_size(px(theme.size + 3.))
                .font_weight(FontWeight::SEMIBOLD)
                .child("Page details"),
        )
        .child(
            div()
                .text_color(rgb(theme.secondary))
                .child("Page input is paused while this dialog is open."),
        )
        .child(div().text_color(rgb(theme.foreground)).child(format!(
            "{} {} · {}",
            origin.badge_glyph(),
            origin.security_label(),
            address
        )))
        .child(div().text_color(rgb(theme.secondary)).child(format!(
            "Document {document} · {a11y_nodes} accessible nodes"
        )))
        .child(
            div().flex().justify_end().child(
                div()
                    .id("browser-dialog-close")
                    .role(Role::Button)
                    .aria_label("Close dialog")
                    .track_focus(dialog_close_focus)
                    .tab_stop(true)
                    .cursor_pointer()
                    .px(px(12.))
                    .py(px(6.))
                    .rounded(px(4.))
                    .bg(rgb(theme.accent))
                    .text_color(rgb(theme.background))
                    .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.dismiss_overlay(Some(pointer_button(event.button)), window, cx);
                    }))
                    .on_a11y_action(A11yActionKind::Click, move |_, window, cx| {
                        let _ = dismiss_entity
                            .update(cx, |this, cx| this.dismiss_overlay(None, window, cx));
                    })
                    .child("Close dialog"),
            ),
        )
}

fn render_archive_card(
    scope: ArchiveScope,
    controller: &ShellController,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let rows: Vec<(String, String, Option<String>)> = match scope {
        ArchiveScope::Visited => controller
            .recent_visits(24)
            .into_iter()
            .map(|(url, title, host)| (tab_display_label(&title, &url), host, Some(url)))
            .collect(),
        ArchiveScope::Saved => controller
            .saved_bookmarks()
            .into_iter()
            .map(|b| (b.title, b.canonical_url, Some(b.url)))
            .collect(),
        ArchiveScope::ReadingList => controller
            .reading_items()
            .into_iter()
            .map(|r| (r.title, r.site, Some(r.url)))
            .collect(),
        ArchiveScope::Notes => controller
            .notes_meta()
            .into_iter()
            .map(|n| (n.title, n.file_path, n.canonical_url))
            .collect(),
        ArchiveScope::Downloads => controller
            .downloads()
            .into_iter()
            .map(|d| (d.filename, d.target_path, None))
            .collect(),
    };

    modal_shell("browser-archive-card", "Archive", 560., theme)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(theme.size + 3.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("◷ Archive"),
                )
                .child(
                    div()
                        .id("archive-close")
                        .role(Role::Button)
                        .aria_label("Close archive")
                        .cursor_pointer()
                        .px(px(8.))
                        .py(px(3.))
                        .rounded(px(4.))
                        .text_color(rgb(theme.secondary))
                        .hover(|s| s.bg(rgb(theme.selection)))
                        .on_any_mouse_down(cx.listener(
                            |this, event: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                this.dismiss_overlay(
                                    Some(pointer_button(event.button)),
                                    window,
                                    cx,
                                );
                            },
                        ))
                        .child("Esc"),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap(px(4.))
                .children(ArchiveScope::ALL.into_iter().map(|s| {
                    let active = s == scope;
                    div()
                        .id(s.label())
                        .role(Role::Button)
                        .cursor_pointer()
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(rgb(if active { theme.accent } else { theme.border }))
                        .bg(rgb(if active { theme.selection } else { theme.field }))
                        .text_color(rgb(if active {
                            theme.foreground
                        } else {
                            theme.secondary
                        }))
                        .on_any_mouse_down(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.set_archive_scope(s, cx);
                        }))
                        .child(s.label())
                })),
        )
        .child(
            div()
                .id("archive-list")
                .max_h(px(320.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(4.))
                .map(|list| {
                    if rows.is_empty() {
                        list.child(
                            div()
                                .py(px(20.))
                                .text_color(rgb(theme.secondary))
                                .child(format!("No {} entries yet.", scope.label().to_lowercase())),
                        )
                    } else {
                        list.children(rows.into_iter().enumerate().map(
                            |(i, (title, meta, url))| {
                                let clickable = url.is_some();
                                div()
                                    .id(("archive-row", i))
                                    .role(Role::Button)
                                    .px(px(8.))
                                    .py(px(6.))
                                    .rounded(px(4.))
                                    .bg(rgb(theme.field))
                                    .border_1()
                                    .border_color(rgb(theme.border))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(10.))
                                    .when(clickable, |row| {
                                        let target_url = url.unwrap();
                                        row.cursor_pointer()
                                            .hover(|s| s.border_color(rgb(theme.accent)))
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
                                                    this.navigate_to(
                                                        Page::from_stored_url(&target_url),
                                                        window,
                                                        cx,
                                                    );
                                                },
                                            ))
                                    })
                                    .child(div().flex_1().min_w_0().truncate().child(title))
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_size(px(10.))
                                            .text_color(rgb(theme.secondary))
                                            .child(meta),
                                    )
                            },
                        ))
                    }
                }),
        )
}

fn render_overview_card(
    controller: &ShellController,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let active_id = controller.active_tab_id();
    let tabs: Vec<(usize, TabId, String, String, bool)> = controller
        .state()
        .window(controller.window_id())
        .map(|w| {
            w.tabs
                .iter()
                .enumerate()
                .filter_map(|(i, &tid)| {
                    let tab = controller.tab(tid)?;
                    let origin = classify_origin(&tab.current_url);
                    Some((
                        i + 1,
                        tid,
                        tab_display_label(&tab.title, &tab.current_url),
                        format!("{} {}", origin.badge_glyph(), origin.host),
                        active_id == Some(tid),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();

    modal_shell("browser-overview-card", "Tab Overview", 580., theme)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(theme.size + 3.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("▦ Tab Overview · {} open", tabs.len())),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("overview-new-tab")
                                .role(Role::Button)
                                .aria_label("New tab")
                                .cursor_pointer()
                                .px(px(10.))
                                .py(px(4.))
                                .rounded(px(4.))
                                .bg(rgb(theme.selection))
                                .text_color(rgb(theme.accent))
                                .on_any_mouse_down(cx.listener(
                                    |this, event: &MouseDownEvent, window, cx| {
                                        cx.stop_propagation();
                                        this.dismiss_overlay(
                                            Some(pointer_button(event.button)),
                                            window,
                                            cx,
                                        );
                                        this.open_new_tab(window, cx);
                                    },
                                ))
                                .child("+"),
                        )
                        .child(
                            div()
                                .id("overview-close")
                                .role(Role::Button)
                                .aria_label("Close overview")
                                .cursor_pointer()
                                .px(px(8.))
                                .py(px(4.))
                                .rounded(px(4.))
                                .text_color(rgb(theme.secondary))
                                .hover(|s| s.bg(rgb(theme.selection)))
                                .on_any_mouse_down(cx.listener(
                                    |this, event: &MouseDownEvent, window, cx| {
                                        cx.stop_propagation();
                                        this.dismiss_overlay(
                                            Some(pointer_button(event.button)),
                                            window,
                                            cx,
                                        );
                                    },
                                ))
                                .child("Esc"),
                        ),
                ),
        )
        .child(
            div()
                .id("overview-grid")
                .max_h(px(340.))
                .overflow_y_scroll()
                .flex()
                .flex_wrap()
                .gap(px(8.))
                .children(tabs.into_iter().map(|(idx, tid, title, host, is_active)| {
                    div()
                        .id(("overview-tab", idx))
                        .role(Role::Button)
                        .w(px(174.))
                        .p(px(10.))
                        .rounded(px(6.))
                        .bg(rgb(if is_active {
                            theme.selection
                        } else {
                            theme.field
                        }))
                        .border_1()
                        .border_color(rgb(if is_active {
                            theme.accent
                        } else {
                            theme.border
                        }))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .cursor_pointer()
                        .hover(|s| s.border_color(rgb(theme.accent)))
                        .on_any_mouse_down(cx.listener(
                            move |this, event: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                if event.button == MouseButton::Middle {
                                    this.close_tab_by_id(tid, window, cx);
                                    return;
                                }
                                if event.button != MouseButton::Left {
                                    return;
                                }
                                this.dismiss_overlay(
                                    Some(pointer_button(event.button)),
                                    window,
                                    cx,
                                );
                                this.activate_tab_by_id(tid, window, cx);
                            },
                        ))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .text_color(rgb(theme.secondary))
                                        .child(format!("#{idx}")),
                                )
                                .child(
                                    div()
                                        .id(("overview-tab-close", idx))
                                        .role(Role::Button)
                                        .aria_label("Close tab")
                                        .px(px(4.))
                                        .rounded(px(3.))
                                        .text_color(rgb(theme.secondary))
                                        .hover(|s| {
                                            s.bg(rgb(theme.background))
                                                .text_color(rgb(theme.foreground))
                                        })
                                        .on_any_mouse_down(cx.listener(
                                            move |this, _: &MouseDownEvent, window, cx| {
                                                cx.stop_propagation();
                                                this.close_tab_by_id(tid, window, cx);
                                            },
                                        ))
                                        .child("×"),
                                ),
                        )
                        .child(
                            div()
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.foreground))
                                .child(title),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(10.))
                                .text_color(rgb(theme.secondary))
                                .child(host),
                        )
                })),
        )
}

/// Compact floating card displayed while the user holds `Ctrl+Tab` to cycle recent tabs.
pub fn render_mru_switcher(
    controller: &ShellController,
    theme: &Theme,
) -> Option<impl IntoElement + use<>> {
    let cycle = controller.mru_cycle()?;
    if cycle.frozen_order.len() < 2 {
        return None;
    }
    let rows: Vec<(usize, String, String, bool)> = cycle
        .frozen_order
        .iter()
        .enumerate()
        .filter_map(|(idx, &tid)| {
            let tab = controller.tab(tid)?;
            Some((
                idx,
                tab_display_label(&tab.title, &tab.current_url),
                classify_origin(&tab.current_url).host,
                idx == cycle.cursor,
            ))
        })
        .collect();

    Some(
        div()
            .id("mru-switcher")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(380.))
                    .p(px(12.))
                    .rounded(px(8.))
                    .bg(rgb(theme.background))
                    .border_1()
                    .border_color(rgb(theme.accent))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(rgb(theme.secondary))
                            .child("Recent tabs · release Ctrl to switch · Esc to cancel"),
                    )
                    .children(rows.into_iter().map(|(i, title, host, selected)| {
                        div()
                            .id(("mru-row", i))
                            .px(px(8.))
                            .py(px(6.))
                            .rounded(px(4.))
                            .bg(rgb(if selected {
                                theme.selection
                            } else {
                                theme.background
                            }))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(rgb(if selected {
                                        theme.foreground
                                    } else {
                                        theme.secondary
                                    }))
                                    .when(selected, |t| t.font_weight(FontWeight::SEMIBOLD))
                                    .child(title),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(10.))
                                    .text_color(rgb(theme.secondary))
                                    .child(host),
                            )
                    })),
            ),
    )
}

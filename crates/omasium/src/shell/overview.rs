//! Full-viewport Tab Overview (`Ctrl+Shift+A`, `mockups/folders.html`, `docs/organization.md` §4).
//!
//! Renders as a full-viewport tiled zoom-out surface filling the main content area
//! (canvas `theme.background`, zero modal box, zero scrim; 30 px top bar and left rail
//! stay intact; `Esc` returns cleanly to the live page).
//!
//! Layout & interaction:
//! - Top `ovBar` strip (`border_b` hairline): instant search input, segmented filter
//!   (`All | Open tabs | Pins & folders | Awake only`), `+ New tab` (triggers Arc-style
//!   `Ctrl+T` palette), and `Esc` close.
//! - Scrollable responsive card grid (`max_w(1280)` centered, `>= 224 px` 16:10 visual
//!   cards) grouped under uppercase muted **`OPEN TABS`** and **`PINS & FOLDERS`** headers.
//! - Shows live cached tab thumbnails (or stylized domain preview card, and masked lock
//!   card for Private tabs), real site favicons preserving original curves, lifecycle
//!   badge (`Awake` / `Frozen` / `Cold · 0 MiB`), hover close `×`, and active accent border.
//! - Full keyboard navigation: `← ↑ ↓ →`, `Enter` to focus tab/pin, `Delete` to close
//!   ordinary tab, `Esc` to exit.

use std::cell::Cell;
use std::sync::Arc;

use gpui::{
    AnyElement, Context, Entity, FontWeight, Image, ImageSource, KeyDownEvent, MouseButton,
    ObjectFit, RenderImage, Role, SharedString, div, img, prelude::*, px, rgb,
};
use gpui_base::input::{Input as SearchInput, InputState};
use omasium_core::{PinId, RailEntry, TabId, TabLifecycleTier};

use crate::{Shell, Theme};

use super::cef_engine::ShellController;
use super::icons::{Icon, icon_svg, keybind_tooltip, render_site_favicon};
use super::origin::{host_from_url, tab_display_label};

/// Segmented filter in the top `ovBar` of Tab Overview (`mockups/folders.html`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OverviewFilter {
    #[default]
    All,
    OpenTabs,
    PinsAndFolders,
    AwakeOnly,
}

impl OverviewFilter {
    pub const ALL: [Self; 4] = [
        Self::All,
        Self::OpenTabs,
        Self::PinsAndFolders,
        Self::AwakeOnly,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::OpenTabs => "Open tabs",
            Self::PinsAndFolders => "Pins & folders",
            Self::AwakeOnly => "Awake only",
        }
    }
}

/// Lifecycle state badge rendered on each Tab Overview card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverviewLifecycle {
    Awake,
    Frozen,
    Cold,
}

impl OverviewLifecycle {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Awake => "Awake",
            Self::Frozen => "Frozen",
            Self::Cold => "Cold · 0 MiB",
        }
    }
}

/// Action dispatched when activating (`Enter` / click) or closing (`Delete` / `×`) a card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverviewTarget {
    Tab(TabId),
    Pin(PinId),
}

/// Single visual card displayed in the full-viewport Tab Overview grid.
#[derive(Clone)]
pub struct OverviewCard {
    pub target: OverviewTarget,
    pub title: String,
    pub host: String,
    pub url: String,
    pub folder_tag: Option<String>,
    pub is_active: bool,
    pub is_private: bool,
    pub lifecycle: OverviewLifecycle,
    pub favicon: Option<Arc<Image>>,
    pub thumbnail: Option<Arc<RenderImage>>,
}

/// Grouped cards for the two Overview sections (`OPEN TABS` and `PINS & FOLDERS`).
#[derive(Default)]
pub struct OverviewSections {
    pub open_tabs: Vec<OverviewCard>,
    pub pins_and_folders: Vec<OverviewCard>,
}

impl OverviewSections {
    #[must_use]
    pub fn total_len(&self) -> usize {
        self.open_tabs.len() + self.pins_and_folders.len()
    }

    #[must_use]
    pub fn get_flat(&self, idx: usize) -> Option<&OverviewCard> {
        if idx < self.open_tabs.len() {
            self.open_tabs.get(idx)
        } else {
            self.pins_and_folders.get(idx - self.open_tabs.len())
        }
    }
}

fn lifecycle_for_tier(tier: TabLifecycleTier, has_view: bool) -> OverviewLifecycle {
    if !has_view {
        return OverviewLifecycle::Cold;
    }
    match tier {
        TabLifecycleTier::T0Focused
        | TabLifecycleTier::T1VisibleUnfocused
        | TabLifecycleTier::T2Hidden => OverviewLifecycle::Awake,
        TabLifecycleTier::T3Frozen => OverviewLifecycle::Frozen,
        TabLifecycleTier::T4Hibernated | TabLifecycleTier::T5Cold => OverviewLifecycle::Cold,
    }
}

/// Collect and filter Overview cards from live `ShellController` + `Shell` favicons/thumbnails.
#[must_use]
pub fn collect_overview_sections(
    shell: &Shell,
    controller: &ShellController,
    raw_query: &str,
    filter: OverviewFilter,
) -> OverviewSections {
    let q = raw_query.trim().to_ascii_lowercase();
    let active_tab_id = controller.active_tab_id();
    let entries = controller.rail_entries();
    let mut sections = OverviewSections::default();

    let matches_query = |title: &str, host: &str, url: &str, folder: Option<&str>| -> bool {
        if q.is_empty() {
            return true;
        }
        title.to_ascii_lowercase().contains(&q)
            || host.to_ascii_lowercase().contains(&q)
            || url.to_ascii_lowercase().contains(&q)
            || folder.is_some_and(|f| f.to_ascii_lowercase().contains(&q))
    };

    for entry in entries {
        match entry {
            RailEntry::Tab(tab_id) => {
                if filter == OverviewFilter::PinsAndFolders {
                    continue;
                }
                let Some(tab) = controller.tab(tab_id) else {
                    continue;
                };
                let lifecycle = lifecycle_for_tier(tab.lifecycle.observed, tab.view_id.is_some());
                if filter == OverviewFilter::AwakeOnly && lifecycle != OverviewLifecycle::Awake {
                    continue;
                }
                let title = tab_display_label(&tab.title, &tab.current_url);
                let host = host_from_url(&tab.current_url);
                let display_host = if host.is_empty() {
                    tab.current_url.clone()
                } else {
                    host
                };
                if !matches_query(&title, &display_host, &tab.current_url, None) {
                    continue;
                }
                let favicon = shell
                    .favicon_for_tab(tab.view_id, &tab.current_url)
                    .cloned();
                let thumbnail = if tab.is_private {
                    None
                } else {
                    tab.view_id.and_then(|vid| shell.thumbnail_for_view(vid))
                };
                sections.open_tabs.push(OverviewCard {
                    target: OverviewTarget::Tab(tab_id),
                    title,
                    host: display_host,
                    url: tab.current_url.clone(),
                    folder_tag: None,
                    is_active: active_tab_id == Some(tab_id),
                    is_private: tab.is_private,
                    lifecycle,
                    favicon,
                    thumbnail,
                });
            }
            RailEntry::Pin(pin_id) => {
                if filter == OverviewFilter::OpenTabs {
                    continue;
                }
                let Some(pin) = controller.pin(pin_id) else {
                    continue;
                };
                let linked_tab = pin.tab_id.and_then(|tid| controller.tab(tid));
                let lifecycle = match linked_tab {
                    Some(t) => lifecycle_for_tier(t.lifecycle.observed, t.view_id.is_some()),
                    None => OverviewLifecycle::Cold,
                };
                if filter == OverviewFilter::AwakeOnly && lifecycle != OverviewLifecycle::Awake {
                    continue;
                }
                let title = tab_display_label(&pin.title, &pin.current_url);
                let host = host_from_url(&pin.current_url);
                let display_host = if host.is_empty() {
                    pin.current_url.clone()
                } else {
                    host
                };
                let folder_tag = pin
                    .folder_id
                    .and_then(|fid| controller.folder(fid))
                    .map(|f| f.title.clone());
                if !matches_query(
                    &title,
                    &display_host,
                    &pin.current_url,
                    folder_tag.as_deref(),
                ) {
                    continue;
                }
                let view_id = linked_tab.and_then(|t| t.view_id);
                let favicon = shell.favicon_for_tab(view_id, &pin.current_url).cloned();
                let thumbnail = view_id.and_then(|vid| shell.thumbnail_for_view(vid));
                sections.pins_and_folders.push(OverviewCard {
                    target: OverviewTarget::Pin(pin_id),
                    title,
                    host: display_host,
                    url: pin.current_url.clone(),
                    folder_tag,
                    is_active: pin.tab_id.is_some() && pin.tab_id == active_tab_id,
                    is_private: false,
                    lifecycle,
                    favicon,
                    thumbnail,
                });
            }
            RailEntry::Folder { .. } | RailEntry::SplitPair(_) => {}
        }
    }

    sections
}

/// Compute directional grid navigation step (`← ↑ ↓ →`) across `total` cards with `cols` columns.
#[must_use]
pub fn step_overview_index(current: usize, total: usize, cols: usize, key: &str) -> usize {
    if total == 0 {
        return 0;
    }
    let idx = current.min(total - 1);
    let cols = cols.max(1);
    match key {
        "left" => idx.saturating_sub(1),
        "right" => (idx + 1).min(total - 1),
        "up" => idx.saturating_sub(cols),
        "down" => (idx + cols).min(total - 1),
        _ => idx,
    }
}

fn render_overview_card(
    flat_idx: usize,
    card: &OverviewCard,
    is_selected: bool,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let target = card.target;
    let close_tab_id = match target {
        OverviewTarget::Tab(tid) => Some(tid),
        OverviewTarget::Pin(_) => None,
    };
    let hover_bg = theme.hover_fill();
    let card_group: SharedString = format!("overview-card-{flat_idx}").into();
    let close_group = card_group.clone();
    let lifecycle_color = match card.lifecycle {
        OverviewLifecycle::Awake => theme.success,
        OverviewLifecycle::Frozen => theme.info,
        OverviewLifecycle::Cold => theme.muted,
    };

    let border_color = if is_selected || card.is_active {
        theme.accent
    } else {
        theme.hairline
    };

    let preview_body: AnyElement = if card.is_private {
        div()
            .size_full()
            .bg(rgb(theme.wash))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .child(icon_svg(Icon::PrivateMask, 24., theme.muted))
            .child(
                div()
                    .text_size(px(theme.text_meta()))
                    .text_color(rgb(theme.muted))
                    .child("Private tab"),
            )
            .into_any_element()
    } else if let Some(ref thumb) = card.thumbnail {
        img(ImageSource::Render(Arc::clone(thumb)))
            .size_full()
            .object_fit(ObjectFit::Cover)
            .into_any_element()
    } else {
        // Stylized calm domain preview card when cold or native page.
        div()
            .size_full()
            .bg(rgb(theme.wash))
            .p(px(12.))
            .flex()
            .flex_col()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(div().size(px(5.)).rounded_full().bg(rgb(theme.hairline)))
                    .child(div().size(px(5.)).rounded_full().bg(rgb(theme.hairline)))
                    .child(
                        div()
                            .h(px(4.))
                            .w(px(64.))
                            .rounded(px(2.))
                            .bg(rgb(theme.hairline)),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(6.))
                    .child(render_site_favicon(
                        card.favicon.as_ref(),
                        &card.url,
                        28.,
                        theme.muted,
                        false,
                    ))
                    .child(
                        div()
                            .max_w(px(190.))
                            .truncate()
                            .font_family(theme.font_mono.clone())
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.muted))
                            .child(card.host.clone()),
                    ),
            )
            .into_any_element()
    };

    div()
        .id(("overview-card", flat_idx))
        .group(card_group)
        .role(Role::Button)
        .aria_label(card.title.clone())
        .w(px(240.))
        .flex_none()
        .rounded(px(8.))
        .overflow_hidden()
        .bg(rgb(theme.field))
        .border_1()
        .border_color(rgb(border_color))
        .when(is_selected, |el| el.shadow(theme.card_shadow()))
        .cursor_pointer()
        .hover(move |s| s.border_color(rgb(theme.accent)))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.activate_overview_target(target, window, cx);
        }))
        .flex()
        .flex_col()
        // 16:10 preview box (`240 × 150`)
        .child(
            div()
                .relative()
                .w_full()
                .h(px(142.))
                .border_b_1()
                .border_color(rgb(theme.hairline))
                .overflow_hidden()
                .child(preview_body)
                // Lifecycle pill bottom-left
                .child(
                    div()
                        .absolute()
                        .left(px(8.))
                        .bottom(px(8.))
                        .px(px(6.))
                        .py(px(2.))
                        .rounded(px(4.))
                        .bg(rgb(theme.background))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .font_family(theme.font_mono.clone())
                        .text_size(px(10.))
                        .text_color(rgb(lifecycle_color))
                        .child(card.lifecycle.label()),
                )
                // Hover close `×` top-right (ordinary tabs only)
                .when_some(close_tab_id, |preview, tid| {
                    preview.child(
                        div()
                            .id(("overview-card-close", flat_idx))
                            .role(Role::Button)
                            .aria_label("Close tab")
                            .absolute()
                            .top(px(6.))
                            .right(px(6.))
                            .w(px(22.))
                            .h(px(22.))
                            .rounded(px(5.))
                            .bg(rgb(theme.background))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(!is_selected, |el| {
                                el.opacity(0.).group_hover(close_group, |s| s.opacity(1.))
                            })
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .tooltip(keybind_tooltip("Close tab", Some("Delete"), theme))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.close_tab_by_id(tid, window, cx);
                            }))
                            .child(icon_svg(Icon::Close, 12., theme.muted)),
                    )
                }),
        )
        // Card metadata footer
        .child(
            div()
                .px(px(10.))
                .py(px(8.))
                .flex()
                .items_center()
                .gap(px(8.))
                .child(render_site_favicon(
                    card.favicon.as_ref(),
                    &card.url,
                    16.,
                    theme.muted,
                    card.is_private,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .truncate()
                                .text_size(px(theme.text_ui()))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.foreground))
                                .child(card.title.clone()),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .child(match card.folder_tag {
                                    Some(ref folder) => format!("{folder} · {}", card.host),
                                    None => card.host.clone(),
                                }),
                        ),
                ),
        )
        .into_any_element()
}

/// Render the full-viewport Tab Overview (`Ctrl+Shift+A`, matching `mockups/folders.html`).
#[allow(clippy::too_many_arguments)]
pub fn render_overview_page(
    sections: &OverviewSections,
    filter: OverviewFilter,
    selected_idx: usize,
    cols_cell: &Cell<usize>,
    viewport_width_px: f32,
    search_entity: &Entity<InputState>,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let total = sections.total_len();
    let active_idx = if total == 0 {
        0
    } else {
        selected_idx.min(total - 1)
    };
    let usable_w = (viewport_width_px - 48.).clamp(240., 1280.);
    let cols = ((usable_w + 14.) / (240. + 14.)).floor().max(1.) as usize;
    cols_cell.set(cols);

    let hover_bg = theme.hover_fill();
    let open_count = sections.open_tabs.len();
    let pins_count = sections.pins_and_folders.len();

    let open_cards: Vec<AnyElement> = sections
        .open_tabs
        .iter()
        .enumerate()
        .map(|(i, card)| render_overview_card(i, card, i == active_idx, theme, cx))
        .collect();

    let pin_cards: Vec<AnyElement> = sections
        .pins_and_folders
        .iter()
        .enumerate()
        .map(|(i, card)| {
            let flat_idx = open_count + i;
            render_overview_card(flat_idx, card, flat_idx == active_idx, theme, cx)
        })
        .collect();

    div()
        .id("overview-full-page")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .bg(rgb(theme.background))
        .flex()
        .flex_col()
        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            let ks = &event.keystroke;
            if ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform {
                return;
            }
            match ks.key.as_str() {
                "left" | "right" | "up" | "down" => {
                    this.step_overview_selection(ks.key.as_str(), cx);
                    cx.stop_propagation();
                }
                "enter" => {
                    this.activate_selected_overview_card(window, cx);
                    cx.stop_propagation();
                }
                "delete" => {
                    this.close_selected_overview_tab(window, cx);
                    cx.stop_propagation();
                }
                "escape" => {
                    this.dismiss_overlay(None, window, cx);
                    cx.stop_propagation();
                }
                _ => {}
            }
        }))
        // Top `ovBar` strip (`border_b` hairline)
        .child(
            div()
                .id("overview-bar")
                .flex_none()
                .w_full()
                .px(px(24.))
                .py(px(10.))
                .bg(rgb(theme.field))
                .border_b_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                // Instant search box
                .child(
                    div()
                        .w(px(280.))
                        .max_w(px(340.))
                        .flex_shrink(1.)
                        .h(px(28.))
                        .px(px(8.))
                        .rounded(px(5.))
                        .bg(rgb(theme.background))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(icon_svg(Icon::Search, 14., theme.muted))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(theme.text_meta()))
                                .child(SearchInput::new(search_entity)),
                        ),
                )
                // Segmented filter (`All | Open tabs | Pins & folders | Awake only`)
                .child(
                    div()
                        .flex_none()
                        .p(px(2.))
                        .rounded(px(6.))
                        .bg(rgb(theme.background))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .children(
                            OverviewFilter::ALL
                                .into_iter()
                                .enumerate()
                                .map(|(f_idx, f)| {
                                    let active = f == filter;
                                    div()
                                        .id(("overview-filter", f_idx))
                                        .role(Role::Button)
                                        .cursor_pointer()
                                        .px(px(9.))
                                        .py(px(4.))
                                        .rounded(px(4.))
                                        .when(active, |el| el.bg(rgb(theme.selection)))
                                        .text_size(px(theme.text_meta()))
                                        .when(active, |t| t.font_weight(FontWeight::MEDIUM))
                                        .text_color(rgb(if active {
                                            theme.foreground
                                        } else {
                                            theme.muted
                                        }))
                                        .hover(move |s| s.text_color(rgb(theme.foreground)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.set_overview_filter(f, cx);
                                        }))
                                        .child(f.label())
                                }),
                        ),
                )
                // Right actions: `+ New tab` + `Esc` close
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("overview-new-tab")
                                .role(Role::Button)
                                .aria_label("New tab")
                                .cursor_pointer()
                                .h(px(28.))
                                .px(px(10.))
                                .rounded(px(5.))
                                .border_1()
                                .border_color(rgb(theme.hairline))
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .text_size(px(theme.text_meta()))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.foreground))
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .tooltip(keybind_tooltip("New tab", Some("Ctrl T"), theme))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_command_palette(true, window, cx);
                                }))
                                .child(icon_svg(Icon::Plus, 14., theme.foreground))
                                .child("New tab"),
                        )
                        .child(
                            div()
                                .id("overview-close")
                                .role(Role::Button)
                                .aria_label("Close tab overview")
                                .cursor_pointer()
                                .w(px(28.))
                                .h(px(28.))
                                .rounded(px(5.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .tooltip(keybind_tooltip("Close overview", Some("Esc"), theme))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.dismiss_overlay(None, window, cx);
                                }))
                                .child(icon_svg(Icon::Close, 15., theme.muted)),
                        ),
                ),
        )
        // Scrollable responsive grid (`max_w(1280)` centered)
        .child(
            div()
                .id("overview-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .px(px(24.))
                .py(px(22.))
                .child(
                    div()
                        .w_full()
                        .max_w(px(1280.))
                        .flex()
                        .flex_col()
                        .gap(px(24.))
                        .when(total == 0, |grid| {
                            grid.child(
                                div()
                                    .py(px(48.))
                                    .text_size(px(theme.text_ui()))
                                    .text_color(rgb(theme.muted))
                                    .child("No tabs match the current filter."),
                            )
                        })
                        .when(!open_cards.is_empty(), |grid| {
                            grid.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(12.))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.))
                                            .text_size(px(theme.text_meta()))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(theme.muted))
                                            .child("OPEN TABS")
                                            .child(
                                                div()
                                                    .font_family(theme.font_mono.clone())
                                                    .child(open_count.to_string()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .flex()
                                            .flex_wrap()
                                            .gap(px(14.))
                                            .children(open_cards),
                                    ),
                            )
                        })
                        .when(!pin_cards.is_empty(), |grid| {
                            grid.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(12.))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.))
                                            .text_size(px(theme.text_meta()))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(theme.muted))
                                            .child("PINS & FOLDERS")
                                            .child(
                                                div()
                                                    .font_family(theme.font_mono.clone())
                                                    .child(pins_count.to_string()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .flex()
                                            .flex_wrap()
                                            .gap(px(14.))
                                            .children(pin_cards),
                                    ),
                            )
                        }),
                ),
        )
        // Quiet footer hint
        .child(
            div()
                .flex_none()
                .w_full()
                .border_t_1()
                .border_color(rgb(theme.hairline))
                .px(px(24.))
                .py(px(8.))
                .flex()
                .justify_center()
                .child(
                    div()
                        .w_full()
                        .max_w(px(1280.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(format!("{open_count} open · {pins_count} pinned"))
                        .child("← ↑ ↓ → navigate · Enter focus · Delete close · Esc exit"),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overview_grid_navigation_steps_cleanly_in_all_directions() {
        assert_eq!(step_overview_index(0, 6, 3, "right"), 1);
        assert_eq!(step_overview_index(1, 6, 3, "down"), 4);
        assert_eq!(step_overview_index(4, 6, 3, "left"), 3);
        assert_eq!(step_overview_index(4, 6, 3, "up"), 1);
        assert_eq!(step_overview_index(0, 6, 3, "left"), 0);
        assert_eq!(step_overview_index(5, 6, 3, "right"), 5);
        assert_eq!(step_overview_index(0, 0, 3, "down"), 0);
    }
}

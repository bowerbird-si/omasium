//! Lightweight `About` Right Panel inspector drawer shell (`docs/right-panel.md` §1 & §2).
//!
//! - 0 px horizontal right chrome when closed.
//! - Docks cleanly when remaining page width >= 720 px; overlays cleanly on narrow tiles
//!   without resizing or reflowing CEF.
//! - Phase 5.2 will extend this header with the full 5-tab `About · Note · Read · Saved · Agent`
//!   Right Panel surface.

use gpui::{Context, FontWeight, Role, div, prelude::*, px, rgb};
use omasium::geometry::{PageGeometry, PopupPlacement};
use omasium::pointer::CursorKind;

use crate::{Shell, Theme};

use super::layout::{PanelPresentation, RIGHT_PANEL_WIDTH};
use super::origin::{canonical_url, classify_origin, tab_display_label};
use super::shortcuts::catalog_action_summary;

const INSECURE_RED: u32 = 0xea6962;

#[derive(Clone)]
pub struct RightPanelInfo {
    pub title: String,
    pub url: String,
    pub profile: String,
    pub workspace: String,
    pub is_pinned: bool,
    pub is_bookmarked: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub document: u64,
    pub tab_count: usize,
    pub frame_info: String,
    pub geometry: Option<PageGeometry>,
    pub popup: Option<PopupPlacement>,
    pub cursor: CursorKind,
    pub captured: bool,
}

pub fn render_right_panel(
    info: RightPanelInfo,
    presentation: PanelPresentation,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let origin = classify_origin(&info.url);
    let title = tab_display_label(&info.title, &info.url);
    let canon = canonical_url(&info.url);
    let is_overlay = presentation == PanelPresentation::Overlay;

    let action_btn =
        |id: &'static str,
         label: &'static str,
         enabled: bool,
         active: bool,
         on_click: fn(&mut Shell, &mut gpui::Window, &mut Context<Shell>)| {
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(label)
                .px(px(8.))
                .py(px(4.))
                .rounded(px(4.))
                .border_1()
                .border_color(rgb(if active { theme.accent } else { theme.border }))
                .bg(rgb(if active {
                    theme.selection
                } else {
                    theme.background
                }))
                .text_size(px((theme.size - 1.0).max(11.)))
                .text_color(rgb(if !enabled {
                    theme.border
                } else if active {
                    theme.accent
                } else {
                    theme.foreground
                }))
                .when(enabled, |btn| {
                    btn.cursor_pointer()
                        .hover(|s| s.bg(rgb(theme.selection)))
                        .on_click(
                            cx.listener(move |this, _, window, cx| on_click(this, window, cx)),
                        )
                })
                .child(label)
        };

    let mut rows: Vec<(&'static str, String)> = vec![
        (
            "Security",
            format!("{} {}", origin.badge_glyph(), origin.security_label()),
        ),
        (
            "Address",
            if info.url.is_empty() {
                "Uncommitted".into()
            } else {
                info.url.clone()
            },
        ),
        ("Profile", info.profile),
        ("Workspace", info.workspace),
        ("Open tabs", info.tab_count.to_string()),
        ("Pipeline", info.frame_info),
        ("Document", info.document.to_string()),
    ];
    if !canon.is_empty() && canon != info.url {
        rows.insert(2, ("Canonical", canon));
    }
    if let Some(geom) = info.geometry {
        let b = geom.snapped;
        rows.push((
            "Viewport",
            format!(
                "{:.0},{:.0} {:.0}×{:.0} @ {}× (rev {})",
                b.x, b.y, b.width, b.height, geom.scale, geom.revision
            ),
        ));
    }
    if let Some(p) = info.popup {
        rows.push((
            "Popup",
            format!(
                "{},{} {}×{}",
                p.drawn_rect.x, p.drawn_rect.y, p.drawn_rect.width, p.drawn_rect.height
            ),
        ));
    }
    rows.push(("Cursor", format!("{:?}", info.cursor)));
    rows.push((
        "Capture",
        if info.captured { "Active" } else { "Idle" }.into(),
    ));

    let header = div()
        .flex_none()
        .px(px(10.))
        .py(px(6.))
        .border_b_1()
        .border_color(rgb(theme.border))
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .px(px(7.))
                        .py(px(2.))
                        .rounded(px(4.))
                        .bg(rgb(theme.selection))
                        .text_color(rgb(theme.accent))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px((theme.size - 0.5).max(11.)))
                        .child("About"),
                )
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(rgb(theme.secondary))
                        .child(if is_overlay { "Overlay" } else { "Docked" }),
                ),
        )
        .child(
            div()
                .id("right-panel-close")
                .role(Role::Button)
                .aria_label(catalog_action_summary("panel.toggle").unwrap_or("Close right panel"))
                .w(px(22.))
                .h(px(22.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_color(rgb(theme.secondary))
                .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
                .on_click(cx.listener(|this, _, window, cx| this.toggle_right_panel(window, cx)))
                .child("×"),
        );

    let body = div()
        .id("right-panel-body")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .p(px(10.))
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(if origin.is_insecure_warning() {
                    INSECURE_RED
                } else {
                    theme.foreground
                }))
                .child(title),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap(px(5.))
                .child(action_btn(
                    "panel-back",
                    "← Back",
                    info.can_go_back,
                    false,
                    |this, window, cx| this.navigate_back(window, cx),
                ))
                .child(action_btn(
                    "panel-forward",
                    "Forward →",
                    info.can_go_forward,
                    false,
                    |this, window, cx| this.navigate_forward(window, cx),
                ))
                .child(action_btn(
                    "panel-reload",
                    "↻ Reload",
                    true,
                    false,
                    |this, window, cx| this.reload_active_tab(window, cx),
                ))
                .child(action_btn(
                    "panel-pin",
                    if info.is_pinned {
                        "Unpin"
                    } else {
                        "Pin to rail"
                    },
                    true,
                    info.is_pinned,
                    |this, _, cx| this.toggle_pin_active(cx),
                ))
                .child(action_btn(
                    "panel-save",
                    if info.is_bookmarked { "Saved" } else { "Save" },
                    true,
                    info.is_bookmarked,
                    |this, _, cx| this.toggle_bookmark_active(cx),
                )),
        )
        .children(rows.into_iter().map(|(label, value)| {
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .pt(px(6.))
                .border_t_1()
                .border_color(rgb(theme.border))
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(rgb(theme.secondary))
                        .child(label),
                )
                .child(
                    div()
                        .text_size(px((theme.size - 0.5).max(11.)))
                        .text_color(rgb(theme.foreground))
                        .child(value),
                )
        }));

    div()
        .id("browser-right-panel")
        .w(px(RIGHT_PANEL_WIDTH))
        .h_full()
        .flex_none()
        .flex()
        .flex_col()
        .bg(rgb(theme.field))
        .border_l_1()
        .border_color(rgb(if is_overlay {
            theme.accent
        } else {
            theme.border
        }))
        .when(is_overlay, |drawer| {
            drawer
                .absolute()
                .top_0()
                .right_0()
                .bottom_0()
                .occlude()
                .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        })
        .child(header)
        .child(body)
}

//! Shared Omarchy-native Right Siderail UI component kit (`Fable 5.2`).
//!
//! Strict visual system:
//! - Panel base surface: `theme.field`.
//! - Cards, wells, segmented tracks, and search fields: `theme.background` with
//!   `1 px` `theme.hairline` borders.
//! - Zero hardcoded hex colors — every surface, hairline, wash, selection, and
//!   semantic status color resolves live from `Theme`.

use gpui::{
    AnyElement, Context, Div, Entity, FontWeight, MouseButton, Role, Stateful, div, prelude::*, px,
    rgb, rgba,
};
use gpui_base::input::{Input as KitInput, InputState};

use crate::{Shell, Theme};

use super::icons::{Icon, icon_svg, keybind_tooltip};

/// Inset card container (`bg background`, `1 px hairline`, `rounded 8`, `p 10`, `gap 8`).
#[must_use]
pub fn card(theme: &Theme) -> Div {
    div()
        .p(px(10.))
        .rounded(px(8.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .flex_col()
        .gap(px(8.))
}

/// Quiet sentence-case section label (`text_meta`, semibold, `muted`).
#[must_use]
pub fn section_label(label: impl Into<String>, theme: &Theme) -> Div {
    div()
        .text_size(px(theme.text_meta()))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(theme.muted))
        .child(label.into())
}

/// Compact 2-column key/value metadata row (`w 76` muted label + foreground value).
#[must_use]
pub fn kv_row(label: &'static str, value: impl Into<String>, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .items_start()
        .gap(px(8.))
        .py(px(3.))
        .child(
            div()
                .flex_none()
                .w(px(76.))
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.muted))
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.foreground))
                .child(value.into()),
        )
        .into_any_element()
}

/// 2-column key/value row accepting an arbitrary right-side element (chips, trailing button, etc.).
#[must_use]
pub fn kv_row_custom(label: &'static str, right: AnyElement, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .py(px(3.))
        .child(
            div()
                .flex_none()
                .w(px(76.))
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.muted))
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(right))
        .into_any_element()
}

/// Collapsible disclosure header (`h 28`, 12 px chevron, semibold label, trailing truncated summary or badge).
#[allow(clippy::too_many_arguments)]
pub fn disclosure_header(
    id: &'static str,
    expanded: bool,
    label: &'static str,
    summary: String,
    summary_color: Option<u32>,
    on_toggle: impl Fn(&mut Shell, &mut gpui::Window, &mut Context<Shell>) + 'static,
    theme: &Theme,
    cx: &Context<Shell>,
) -> Stateful<Div> {
    let hover_bg = theme.hover_fill();
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .h(px(28.))
        .px(px(4.))
        .mx(px(-4.))
        .rounded(px(5.))
        .cursor_pointer()
        .hover(move |s| s.bg(rgb(hover_bg)))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .on_click(cx.listener(move |this, _, window, cx| on_toggle(this, window, cx)))
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(icon_svg(
                    if expanded {
                        Icon::ChevronDown
                    } else {
                        Icon::ChevronRight
                    },
                    12.,
                    theme.muted,
                ))
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.foreground))
                        .child(label),
                ),
        )
        .when(!summary.is_empty(), |row| {
            row.child(
                div().flex_1().min_w_0().flex().justify_end().child(
                    div()
                        .truncate()
                        .font_family(theme.font_mono.clone())
                        .text_size(px(10.))
                        .text_color(rgb(summary_color.unwrap_or(theme.muted)))
                        .child(summary),
                ),
            )
        })
}

/// Recessed segmented control track (`h 28`, `p 2`, `rounded 6`, `bg background`, `1 px hairline`).
#[must_use]
pub fn segmented_track(theme: &Theme) -> Div {
    div()
        .h(px(28.))
        .p(px(2.))
        .rounded(px(6.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .items_center()
        .gap(px(2.))
}

/// Single segment inside [`segmented_track`] (`h 22`, `rounded 4`, `bg selection` when active).
pub fn segment_item(
    id: &'static str,
    label: &'static str,
    active: bool,
    equal_width: bool,
    on_click: impl Fn(&mut Shell, &mut gpui::Window, &mut Context<Shell>) + 'static,
    theme: &Theme,
    cx: &Context<Shell>,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .cursor_pointer()
        .when(equal_width, |el| el.flex_1())
        .when(!equal_width, |el| el.px(px(9.)))
        .h(px(22.))
        .rounded(px(4.))
        .when(active, |el| el.bg(rgb(theme.selection)))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(theme.text_meta()))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(if active {
            theme.foreground
        } else {
            theme.muted
        }))
        .hover(|s| s.text_color(rgb(theme.foreground)))
        .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
        .child(label)
}

/// Clean search field (`h 28`, `px 8`, `rounded 6`, `gap 6`, `Search 13 muted`, `bg background`).
#[must_use]
pub fn search_field(input: &Entity<InputState>, focused: bool, theme: &Theme) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .h(px(28.))
        .px(px(8.))
        .rounded(px(6.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(if focused {
            theme.accent
        } else {
            theme.hairline
        }))
        .flex()
        .items_center()
        .gap(px(6.))
        .child(icon_svg(Icon::Search, 13., theme.muted))
        .child(div().flex_1().min_w_0().child(KitInput::new(input)))
}

/// Tactile filter chip (`h 22`, `px 8`, `rounded 5`; rest hairline border; active `selection`, no border).
#[allow(clippy::too_many_arguments)]
pub fn filter_chip<I: Into<gpui::ElementId>>(
    id: I,
    label: impl Into<String>,
    active: bool,
    leading_icon: Option<Icon>,
    mono: bool,
    on_click: impl Fn(&mut Shell, &mut gpui::Window, &mut Context<Shell>) + 'static,
    theme: &Theme,
    cx: &Context<Shell>,
) -> Stateful<Div> {
    let hover_bg = theme.hover_fill();
    div()
        .id(id)
        .role(Role::Button)
        .flex_none()
        .cursor_pointer()
        .h(px(22.))
        .px(px(8.))
        .rounded(px(5.))
        .border_1()
        .border_color(if active {
            rgba(0x00000000)
        } else {
            rgb(theme.hairline)
        })
        .when(active, |el| el.bg(rgb(theme.selection)))
        .hover(move |s| {
            if active {
                s
            } else {
                s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground))
            }
        })
        .flex()
        .items_center()
        .gap(px(4.))
        .when(mono, |el| el.font_family(theme.font_mono.clone()))
        .text_size(px(theme.text_meta()))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(if active {
            theme.foreground
        } else {
            theme.muted
        }))
        .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
        .when_some(leading_icon, |el, ic| {
            el.child(icon_svg(
                ic,
                11.,
                if active { theme.accent } else { theme.muted },
            ))
        })
        .child(label.into())
}

/// Compact 22×22 icon button (`rounded 5`, 13 px icon, stops left-click propagation inside rows).
#[allow(clippy::too_many_arguments)]
pub fn icon_btn<I: Into<gpui::ElementId>>(
    id: I,
    icon: Icon,
    aria_label: &'static str,
    shortcut: Option<&'static str>,
    destructive: bool,
    stop_prop: bool,
    on_click: impl Fn(&mut Shell, &mut gpui::Window, &mut Context<Shell>) + 'static,
    theme: &Theme,
    cx: &Context<Shell>,
) -> Stateful<Div> {
    let hover_bg = theme.hover_fill();
    let hover_fg = if destructive {
        theme.danger
    } else {
        theme.foreground
    };
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(aria_label)
        .flex_none()
        .w(px(22.))
        .h(px(22.))
        .rounded(px(5.))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(hover_fg)))
        .tooltip(keybind_tooltip(aria_label, shortcut, theme))
        .when(stop_prop, |el| {
            el.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        })
        .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
        .child(icon_svg(icon, 13., theme.muted))
}

/// Compact monospace badge (`h 16`, `px 5`, `rounded 4`, `10 px` medium).
#[must_use]
pub fn badge(label: impl Into<String>, bg: u32, fg: u32, theme: &Theme) -> Div {
    div()
        .flex_none()
        .h(px(16.))
        .px(px(5.))
        .rounded(px(4.))
        .bg(rgb(bg))
        .flex()
        .items_center()
        .justify_center()
        .font_family(theme.font_mono.clone())
        .text_size(px(10.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(fg))
        .child(label.into())
}

/// List group header (`h 24`, `px 8`, sentence-case label + monospace count).
#[must_use]
pub fn group_header(label: impl Into<String>, count: usize, theme: &Theme) -> Div {
    div()
        .h(px(24.))
        .px(px(8.))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .child(section_label(label, theme))
        .child(
            div()
                .flex_none()
                .font_family(theme.font_mono.clone())
                .text_size(px(10.))
                .text_color(rgb(theme.muted))
                .child(count.to_string()),
        )
}

/// 4 px rounded progress bar (`track hairline`, `fill_color` percentage width).
#[must_use]
pub fn progress_bar(fraction: f32, fill_color: u32, theme: &Theme) -> Div {
    let clamped = fraction.clamp(0.0, 1.0);
    div()
        .w_full()
        .h(px(4.))
        .rounded_full()
        .overflow_hidden()
        .bg(rgb(theme.hairline))
        .child(
            div()
                .h_full()
                .w(gpui::relative(clamped))
                .rounded_full()
                .bg(rgb(fill_color)),
        )
}

/// Calm centered empty state (`max_w 220`, 36×36 rounded-8 icon tile, title, muted body, optional actions).
#[must_use]
pub fn empty_state(
    icon: Icon,
    title: impl Into<String>,
    body: impl Into<String>,
    primary: Option<AnyElement>,
    ghost: Option<AnyElement>,
    theme: &Theme,
) -> Div {
    div()
        .w_full()
        .py(px(36.))
        .px(px(16.))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .w_full()
                .max_w(px(220.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .size(px(36.))
                        .rounded(px(8.))
                        .bg(rgb(theme.background))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon_svg(icon, 18., theme.muted)),
                )
                .child(
                    div()
                        .text_size(px(theme.text_ui()))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.foreground))
                        .child(title.into()),
                )
                .child(
                    div()
                        .text_center()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(body.into()),
                )
                .when_some(primary, |col, btn| col.child(div().pt(px(4.)).child(btn)))
                .when_some(ghost, |col, btn| col.child(btn)),
        )
}

/// Primary outlined button for empty states (`h 28`, `px 12`, `rounded 6`, `1 px accent`).
pub fn empty_primary_btn(
    id: &'static str,
    label: &'static str,
    on_click: impl Fn(&mut Shell, &mut gpui::Window, &mut Context<Shell>) + 'static,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let hover_bg = theme.hover_fill();
    div()
        .id(id)
        .role(Role::Button)
        .cursor_pointer()
        .h(px(28.))
        .px(px(12.))
        .rounded(px(6.))
        .border_1()
        .border_color(rgb(theme.accent))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(theme.text_meta()))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(theme.accent))
        .hover(move |s| s.bg(rgb(hover_bg)))
        .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
        .child(label)
        .into_any_element()
}

/// Ghost link button for empty states (`h 24`, `px 10`, `rounded 5`, muted -> foreground).
pub fn empty_ghost_btn(
    id: &'static str,
    label: &'static str,
    on_click: impl Fn(&mut Shell, &mut gpui::Window, &mut Context<Shell>) + 'static,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let hover_bg = theme.hover_fill();
    div()
        .id(id)
        .role(Role::Button)
        .cursor_pointer()
        .h(px(24.))
        .px(px(10.))
        .rounded(px(5.))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(theme.text_meta()))
        .text_color(rgb(theme.muted))
        .hover(move |s| s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground)))
        .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
        .child(label)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Pure time bucketing, download ETA, and file extension badge helpers
// ---------------------------------------------------------------------------

const DAY_SECS: i64 = 86_400;

/// Group a Unix-epoch millisecond timestamp relative to `now_ms`:
/// `"Today"`, `"Yesterday"`, weekday name (`"Monday"`..`"Sunday"`) within the past 6 days,
/// or `"YYYY-MM-DD"` for older entries.
#[must_use]
pub fn history_bucket(timestamp_ms: i64, now_ms: i64) -> String {
    if timestamp_ms <= 0 || now_ms <= 0 {
        return "Earlier".to_owned();
    }
    let ts_day = timestamp_ms.div_euclid(DAY_SECS * 1000);
    let now_day = now_ms.div_euclid(DAY_SECS * 1000);
    let diff = now_day - ts_day;
    if diff <= 0 {
        return "Today".to_owned();
    }
    if diff == 1 {
        return "Yesterday".to_owned();
    }
    if diff < 7 {
        // 1970-01-01 was Thursday (index 4 when 0 = Sunday).
        let weekday = (ts_day + 4).rem_euclid(7);
        return match weekday {
            0 => "Sunday",
            1 => "Monday",
            2 => "Tuesday",
            3 => "Wednesday",
            4 => "Thursday",
            5 => "Friday",
            _ => "Saturday",
        }
        .to_owned();
    }
    let (y, m, d) = civil_from_days(ts_day);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Howard Hinnant's civil-from-days conversion (proleptic Gregorian, UTC).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// Remaining download seconds from received/total bytes and current bytes/sec speed.
#[must_use]
pub fn download_eta_secs(received_bytes: i64, total_bytes: i64, speed_bps: i64) -> Option<u64> {
    if total_bytes <= 0 || speed_bps <= 0 || received_bytes >= total_bytes {
        return None;
    }
    let remaining = (total_bytes - received_bytes.max(0)) as u64;
    let speed = speed_bps as u64;
    Some(remaining.div_ceil(speed))
}

/// Compact human duration (`5 s left`, `3 m left`, `1 h 12 m left`).
#[must_use]
pub fn format_eta_compact(secs: u64) -> String {
    if secs < 60 {
        format!("{secs} s left")
    } else if secs < 3600 {
        let m = secs / 60;
        let s = secs % 60;
        if s == 0 || m >= 10 {
            format!("{m} m left")
        } else {
            format!("{m} m {s} s left")
        }
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        if m == 0 {
            format!("{h} h left")
        } else {
            format!("{h} h {m} m left")
        }
    }
}

/// Uppercase short file extension token for the 28×28 download tile (`ZST`, `PDF`, `TAR`, `FILE`).
#[must_use]
pub fn file_extension_badge(filename: &str) -> String {
    let trimmed = filename.trim();
    let ext = trimmed
        .rsplit_once('.')
        .map(|(_, e)| e)
        .filter(|e| !e.is_empty() && e.len() <= 5 && e.bytes().all(|b| b.is_ascii_alphanumeric()));
    match ext {
        Some(e) => {
            let up = e.to_ascii_uppercase();
            if up.len() > 4 { up[..4].to_owned() } else { up }
        }
        None => "FILE".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_bucket_classifies_today_yesterday_weekdays_and_dates() {
        // 2026-12-18 12:00:00 UTC (Friday) -> day 20805
        let day_ms = DAY_SECS * 1000;
        let fri_noon = 20_805 * day_ms + 12 * 3_600 * 1000;
        assert_eq!(history_bucket(fri_noon - 60_000, fri_noon), "Today");
        assert_eq!(history_bucket(fri_noon - day_ms, fri_noon), "Yesterday");
        assert_eq!(history_bucket(fri_noon - 2 * day_ms, fri_noon), "Wednesday");
        assert_eq!(history_bucket(fri_noon - 6 * day_ms, fri_noon), "Saturday");
        assert_eq!(
            history_bucket(fri_noon - 10 * day_ms, fri_noon),
            "2026-12-08"
        );
    }

    #[test]
    fn download_eta_and_extension_badge_behave_cleanly() {
        assert_eq!(download_eta_secs(4_000_000, 10_000_000, 1_200_000), Some(5));
        assert_eq!(download_eta_secs(10_000_000, 10_000_000, 1_200_000), None);
        assert_eq!(download_eta_secs(100, 1000, 0), None);
        assert_eq!(format_eta_compact(5), "5 s left");
        assert_eq!(format_eta_compact(125), "2 m 5 s left");
        assert_eq!(format_eta_compact(3_900), "1 h 5 m left");
        assert_eq!(file_extension_badge("omasium.tar.zst"), "ZST");
        assert_eq!(file_extension_badge("report.pdf"), "PDF");
        assert_eq!(file_extension_badge("README"), "FILE");
    }
}

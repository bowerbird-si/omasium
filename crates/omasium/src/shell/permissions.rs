//! Trusted native GPUI site-permission prompts (`docs/features.md`, `Phase 5.5`).
//!
//! Renders an Omarchy-themed, non-blocking permission request card anchored beneath
//! the origin pill whenever CEF's `PermissionHandler` requests camera, microphone,
//! screen sharing, geolocation, notifications, clipboard, or MIDI access.
//! Decisions persist per `(profile_id, origin, permission)` in SQLite (and are
//! strictly kept ephemeral in Private workspaces).

use gpui::{Context, FontWeight, MouseButton, Role, div, prelude::*, px, rgb};
use omasium_engine::ViewId;

use crate::{Shell, Theme};

use super::icons::{Icon, icon_svg};

/// An in-flight CEF site permission request awaiting human decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingPermissionPrompt {
    pub prompt_id: u64,
    pub view_id: ViewId,
    pub profile_id: String,
    pub profile_name: String,
    pub origin: String,
    pub permissions: Vec<String>,
    pub is_media: bool,
    pub raw_mask: u32,
    pub is_private: bool,
}

/// Human-readable label for a canonical site permission slug.
#[must_use]
pub fn permission_display_label(slug: &str) -> &'static str {
    match slug {
        "camera" => "Camera",
        "microphone" => "Microphone",
        "screen_share" => "Screen sharing",
        "geolocation" => "Location",
        "notifications" => "Notifications",
        "clipboard" => "Clipboard",
        "midi" => "MIDI devices",
        "local_fonts" => "Local fonts",
        "idle_detection" => "Idle detection",
        "pointer_lock" => "Pointer lock",
        "keyboard_lock" => "Keyboard lock",
        "multiple_downloads" => "Automatic downloads",
        _ => "Site permission",
    }
}

/// Crisp vector icon for a canonical site permission slug.
#[must_use]
pub fn permission_icon(slug: &str) -> Icon {
    match slug {
        "camera" | "screen_share" => Icon::Camera,
        "microphone" => Icon::Mic,
        "notifications" => Icon::Bell,
        "geolocation" => Icon::Compass,
        "clipboard" => Icon::Copy,
        _ => Icon::Lock,
    }
}

/// Build a concise headline like `"Use your camera & microphone"`.
#[must_use]
pub fn permission_summary_sentence(permissions: &[String]) -> String {
    let labels: Vec<&str> = permissions
        .iter()
        .map(|p| permission_display_label(p))
        .collect();
    match labels.as_slice() {
        [] => "Access site permission".to_owned(),
        [only] => format!("Use {only}"),
        [first, second] => format!("Use {first} and {second}"),
        many => format!("Use {}", many.join(", ")),
    }
}

/// Render the non-blocking trusted site permission prompt card anchored top-left
/// inside the viewport (never overlapping page chrome or stealing focus aggressively).
pub fn render_permission_prompt_card(
    prompt: &PendingPermissionPrompt,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let prompt_id = prompt.prompt_id;
    let primary_icon = prompt
        .permissions
        .first()
        .map(|p| permission_icon(p))
        .unwrap_or(Icon::Lock);
    let summary = permission_summary_sentence(&prompt.permissions);
    let origin = if prompt.origin.trim().is_empty() {
        "This site".to_owned()
    } else {
        prompt.origin.clone()
    };
    let scope_note = if prompt.is_private {
        "Private session · not saved to disk".to_owned()
    } else {
        format!("Profile: {}", prompt.profile_name)
    };
    let is_private = prompt.is_private;
    let hover_bg = theme.hover_fill();

    div()
        .id(("site-permission-prompt", prompt_id))
        .role(Role::Dialog)
        .aria_label(format!("{origin} wants to {summary}"))
        .absolute()
        .top(px(12.))
        .left(px(16.))
        .w(px(360.))
        .p(px(14.))
        .rounded(px(10.))
        .bg(rgb(theme.field))
        .border_1()
        .border_color(rgb(theme.hairline))
        .shadow(theme.card_shadow())
        .flex()
        .flex_col()
        .gap(px(10.))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .flex()
                .items_start()
                .gap(px(10.))
                .child(
                    div()
                        .w(px(30.))
                        .h(px(30.))
                        .rounded(px(7.))
                        .bg(rgb(theme.wash))
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_none()
                        .child(icon_svg(primary_icon, 16., theme.accent)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(theme.font_mono.clone())
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .child(origin),
                        )
                        .child(
                            div()
                                .text_size(px(theme.text_ui()))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme.foreground))
                                .child(summary),
                        )
                        .child(
                            div()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .child(scope_note),
                        ),
                )
                .child(
                    div()
                        .id(("perm-dismiss", prompt_id))
                        .role(Role::Button)
                        .aria_label("Dismiss permission prompt")
                        .w(px(22.))
                        .h(px(22.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.resolve_permission_prompt(prompt_id, false, false, cx);
                        }))
                        .child(icon_svg(Icon::Close, 12., theme.muted)),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(6.))
                .child(
                    div()
                        .id(("perm-block", prompt_id))
                        .role(Role::Button)
                        .px(px(10.))
                        .py(px(5.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.resolve_permission_prompt(prompt_id, false, !is_private, cx);
                        }))
                        .child(
                            div()
                                .text_size(px(theme.text_meta()))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.danger))
                                .child("Block"),
                        ),
                )
                .child(
                    div()
                        .id(("perm-allow-once", prompt_id))
                        .role(Role::Button)
                        .px(px(10.))
                        .py(px(5.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.resolve_permission_prompt(prompt_id, true, false, cx);
                        }))
                        .child(
                            div()
                                .text_size(px(theme.text_meta()))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.foreground))
                                .child("Allow once"),
                        ),
                )
                .when(!is_private, |row| {
                    row.child(
                        div()
                            .id(("perm-allow-always", prompt_id))
                            .role(Role::Button)
                            .px(px(12.))
                            .py(px(5.))
                            .rounded(px(6.))
                            .bg(rgb(theme.accent))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.resolve_permission_prompt(prompt_id, true, true, cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(theme.text_meta()))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme.background))
                                    .child("Allow"),
                            ),
                    )
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_labels_and_summary_sentences_are_clean() {
        assert_eq!(permission_display_label("camera"), "Camera");
        assert_eq!(permission_display_label("microphone"), "Microphone");
        assert_eq!(
            permission_summary_sentence(&["camera".into(), "microphone".into()]),
            "Use Camera and Microphone"
        );
        assert_eq!(
            permission_summary_sentence(&["notifications".into()]),
            "Use Notifications"
        );
    }
}

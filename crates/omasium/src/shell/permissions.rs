//! Trusted native GPUI site-permission prompts (`docs/features.md`, `Phase 5.5`).
//!
//! Renders an Omarchy-themed, non-blocking permission request card anchored beneath
//! the origin pill whenever CEF's `PermissionHandler` requests camera, microphone,
//! screen sharing, geolocation, notifications, clipboard, or MIDI access.
//! Decisions persist per `(profile_id, origin, permission)` in SQLite (and are
//! strictly kept ephemeral in Private workspaces).

use std::path::PathBuf;
use std::process::{Command, Stdio};

use gpui::{Context, FontWeight, MouseButton, Role, div, prelude::*, px, rgb};
use omasium_engine::ViewId;

use crate::{Shell, Theme};

use super::icons::{Icon, icon_svg};

/// Permission key prefix in `site_permissions` for remembered external protocol
/// launches (`external_protocol:<scheme>`, e.g. `external_protocol:claude`).
pub const EXTERNAL_PROTOCOL_PERMISSION_PREFIX: &str = "external_protocol:";

/// Build the canonical `site_permissions` key for an external protocol scheme.
#[must_use]
pub fn external_protocol_permission_key(scheme: &str) -> String {
    format!(
        "{EXTERNAL_PROTOCOL_PERMISSION_PREFIX}{}",
        scheme.to_ascii_lowercase()
    )
}

/// Resolved Linux desktop handler for an external URI scheme (`x-scheme-handler/<scheme>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalProtocolHandler {
    pub desktop_id: String,
    pub app_name: String,
}

/// An in-flight external protocol request awaiting human confirmation in GPUI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingExternalProtocolPrompt {
    pub prompt_id: u64,
    pub view_id: ViewId,
    pub profile_id: String,
    pub profile_name: String,
    pub origin: String,
    pub scheme: String,
    pub url: String,
    pub app_name: String,
    pub desktop_id: String,
    pub is_private: bool,
}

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

/// Owned display label supporting dynamic permission keys such as
/// `external_protocol:claude`.
#[must_use]
pub fn permission_display_text(slug: &str) -> String {
    if let Some(scheme) = slug.strip_prefix(EXTERNAL_PROTOCOL_PERMISSION_PREFIX)
        && !scheme.is_empty()
    {
        return format!("Open {scheme}:// links");
    }
    permission_display_label(slug).to_owned()
}

/// Crisp vector icon for a canonical site permission slug.
#[must_use]
pub fn permission_icon(slug: &str) -> Icon {
    if slug.starts_with(EXTERNAL_PROTOCOL_PERMISSION_PREFIX) {
        return Icon::ExternalLink;
    }
    match slug {
        "camera" | "screen_share" => Icon::Camera,
        "microphone" => Icon::Mic,
        "notifications" => Icon::Bell,
        "geolocation" => Icon::Compass,
        "clipboard" => Icon::Copy,
        _ => Icon::Lock,
    }
}

/// Returns `true` when `desktop_id` points back to Omasium itself (preventing
/// recursive self-invocation loops).
#[must_use]
pub fn is_omasium_desktop_id(desktop_id: &str) -> bool {
    let lower = desktop_id.trim().to_ascii_lowercase();
    lower == "omasium.desktop"
        || lower == "omasium-local.desktop"
        || lower == "omarchy-browser.desktop"
        || lower.starts_with("org.omasium.")
}

/// Parse the unlocalized `Name=` value from the `[Desktop Entry]` section of a
/// `.desktop` file.
#[must_use]
pub fn parse_desktop_entry_name(contents: &str) -> Option<String> {
    let mut in_desktop_entry = false;
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if in_desktop_entry && let Some(value) = line.strip_prefix("Name=") {
            let name = value.trim();
            if !name.is_empty() {
                return Some(name.to_owned());
            }
        }
    }
    None
}

fn desktop_application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(xdg_data_home) = std::env::var("XDG_DATA_HOME")
        && !xdg_data_home.trim().is_empty()
    {
        dirs.push(PathBuf::from(xdg_data_home).join("applications"));
    } else if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        dirs.push(PathBuf::from(home).join(".local/share/applications"));
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_owned());
    for entry in data_dirs.split(':').filter(|s| !s.trim().is_empty()) {
        dirs.push(PathBuf::from(entry).join("applications"));
    }
    dirs
}

fn lookup_desktop_app_name(desktop_id: &str) -> Option<String> {
    let clean_id = desktop_id.trim();
    if clean_id.is_empty() || clean_id.contains('/') || clean_id.contains("..") {
        return None;
    }
    for dir in desktop_application_dirs() {
        let path = dir.join(clean_id);
        if let Ok(contents) = std::fs::read_to_string(&path)
            && let Some(name) = parse_desktop_entry_name(&contents)
        {
            return Some(name);
        }
    }
    None
}

/// Resolve the default registered desktop application for `x-scheme-handler/<scheme>`.
///
/// Returns `None` when no handler is registered or when the handler resolves
/// back to Omasium itself.
#[must_use]
pub fn resolve_external_protocol_handler(scheme: &str) -> Option<ExternalProtocolHandler> {
    let lower = scheme.trim().to_ascii_lowercase();
    if lower.is_empty()
        || !lower
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    let mime = format!("x-scheme-handler/{lower}");
    let output = Command::new("xdg-mime")
        .args(["query", "default", &mime])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let desktop_id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if desktop_id.is_empty() || is_omasium_desktop_id(&desktop_id) {
        return None;
    }
    let app_name = lookup_desktop_app_name(&desktop_id).unwrap_or_else(|| {
        desktop_id
            .strip_suffix(".desktop")
            .unwrap_or(&desktop_id)
            .to_owned()
    });
    Some(ExternalProtocolHandler {
        desktop_id,
        app_name,
    })
}

/// Safely launch a validated external protocol URI via `xdg-open`.
pub fn launch_external_protocol_url(url: &str) -> Result<(), String> {
    let Some(scheme) = omasium::extract_external_protocol_scheme(url) else {
        return Err("Blocked unsupported or unsafe external URL scheme".into());
    };
    let Some(_handler) = resolve_external_protocol_handler(&scheme) else {
        return Err(format!("No application registered for {scheme}:// links"));
    };
    Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("Failed to launch {scheme}:// handler: {err}"))?;
    Ok(())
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

/// Render the non-blocking trusted confirmation card when a web page requests
/// opening a registered desktop application via a custom URI scheme (e.g.
/// `claude://`, `vscode://`, `slack://`, `mailto:`).
pub fn render_external_protocol_prompt_card(
    prompt: &PendingExternalProtocolPrompt,
    top_offset_px: f32,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let prompt_id = prompt.prompt_id;
    let origin = if prompt.origin.trim().is_empty() {
        "This site".to_owned()
    } else {
        prompt.origin.clone()
    };
    let headline = format!("Open {}?", prompt.app_name);
    let detail = if prompt.is_private {
        format!(
            "Wants to open {}:// · Private session (not saved)",
            prompt.scheme
        )
    } else {
        format!(
            "Wants to open {}:// · Profile: {}",
            prompt.scheme, prompt.profile_name
        )
    };
    let open_label = format!("Open {}", prompt.app_name);
    let is_private = prompt.is_private;
    let hover_bg = theme.hover_fill();

    div()
        .id(("external-protocol-prompt", prompt_id))
        .role(Role::Dialog)
        .aria_label(format!("{origin} wants to open {}", prompt.app_name))
        .absolute()
        .top(px(top_offset_px))
        .left(px(16.))
        .w(px(380.))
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
                        .child(icon_svg(Icon::ExternalLink, 16., theme.accent)),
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
                                .child(headline),
                        )
                        .child(
                            div()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .child(detail),
                        ),
                )
                .child(
                    div()
                        .id(("ext-proto-dismiss", prompt_id))
                        .role(Role::Button)
                        .aria_label("Dismiss external application prompt")
                        .w(px(22.))
                        .h(px(22.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.resolve_external_protocol_prompt(
                                prompt_id, false, false, window, cx,
                            );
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
                        .id(("ext-proto-cancel", prompt_id))
                        .role(Role::Button)
                        .px(px(10.))
                        .py(px(5.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.resolve_external_protocol_prompt(
                                prompt_id, false, false, window, cx,
                            );
                        }))
                        .child(
                            div()
                                .text_size(px(theme.text_meta()))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.foreground))
                                .child("Cancel"),
                        ),
                )
                .when(!is_private, |row| {
                    row.child(
                        div()
                            .id(("ext-proto-always", prompt_id))
                            .role(Role::Button)
                            .px(px(10.))
                            .py(px(5.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.resolve_external_protocol_prompt(
                                    prompt_id, true, true, window, cx,
                                );
                            }))
                            .child(
                                div()
                                    .text_size(px(theme.text_meta()))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme.foreground))
                                    .child("Always open"),
                            ),
                    )
                })
                .child(
                    div()
                        .id(("ext-proto-open", prompt_id))
                        .role(Role::Button)
                        .px(px(12.))
                        .py(px(5.))
                        .rounded(px(6.))
                        .bg(rgb(theme.accent))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.resolve_external_protocol_prompt(
                                prompt_id, true, false, window, cx,
                            );
                        }))
                        .child(
                            div()
                                .text_size(px(theme.text_meta()))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme.background))
                                .child(open_label),
                        ),
                ),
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
            permission_display_text("external_protocol:claude"),
            "Open claude:// links"
        );
        assert_eq!(
            permission_icon("external_protocol:claude"),
            Icon::ExternalLink
        );
        assert_eq!(
            permission_summary_sentence(&["camera".into(), "microphone".into()]),
            "Use Camera and Microphone"
        );
        assert_eq!(
            permission_summary_sentence(&["notifications".into()]),
            "Use Notifications"
        );
    }

    #[test]
    fn desktop_entry_parser_and_self_handler_guard_work() {
        let sample = "\
[Desktop Entry]
Name=Claude
Comment=Desktop application for Claude.ai
Exec=claude-desktop %U
MimeType=x-scheme-handler/claude;

[Desktop Action NewChat]
Name=New Chat
";
        assert_eq!(parse_desktop_entry_name(sample).as_deref(), Some("Claude"));
        assert!(is_omasium_desktop_id("omasium.desktop"));
        assert!(is_omasium_desktop_id("omasium-local.desktop"));
        assert!(is_omasium_desktop_id("omarchy-browser.desktop"));
        assert!(!is_omasium_desktop_id("com.anthropic.Claude.desktop"));
        assert_eq!(
            external_protocol_permission_key("Claude"),
            "external_protocol:claude"
        );
    }
}

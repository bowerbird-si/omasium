//! The page may report playback failure. Only a browser-owned click can open another app.
use super::*;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MediaProblem {
    pub message: &'static str,
    pub h264: bool,
    pub aac: bool,
}

impl MediaProblem {
    pub fn from_code(code: u8, h264: bool, aac: bool) -> Option<Self> {
        let message = match code {
            2 => "Media network error.",
            3 => "Media decoder failed.",
            4 => "Unsupported media source.",
            _ => return None,
        };
        Some(Self { message, h264, aac })
    }
    pub fn details(self) -> String {
        let support = |yes| if yes { "available" } else { "unavailable" };
        format!(
            "{} Media Source Extensions · H.264 {} · AAC {}",
            self.message,
            support(self.h264),
            support(self.aac)
        )
    }
}

fn handoff_url(address: &str) -> Option<url::Url> {
    let url = url::Url::parse(address).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

const BROWSERS: &[(&str, &str)] = &[
    ("Chrome", "/usr/bin/google-chrome-stable"),
    ("Chromium", "/usr/bin/chromium"),
    ("Firefox", "/usr/bin/firefox"),
    ("Brave", "/usr/bin/brave"),
    ("Vivaldi", "/usr/bin/vivaldi-stable"),
];

impl Shell {
    fn handoff_target(&self) -> Option<(ViewId, u64, url::Url)> {
        let view = self.controller.active_view_id()?;
        if self.controller.view_is_private(view) || self.is_private_step_active() {
            return None;
        }
        let document = self.active_view()?.document_id();
        Some((view, document, handoff_url(self.committed_address())?))
    }

    pub(crate) fn media_details(
        &self,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let problem = self.active_view().and_then(|v| v.media_problem);
        let target = self.handoff_target();
        let show = problem.is_some()
            || target.as_ref().is_some_and(|(_, _, url)| {
                url.host_str().is_some_and(|host| {
                    matches!(
                        host,
                        "x.com" | "www.x.com" | "twitter.com" | "www.twitter.com"
                    )
                })
            });
        let mut actions = div().flex().flex_wrap().gap(px(8.));
        if show {
            if problem.is_some() {
                actions = actions.child(
                    div()
                        .id("retry-media-page")
                        .role(Role::Button)
                        .aria_label("Reload page")
                        .cursor_pointer()
                        .child("Reload page")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.dismiss_overlay(None, window, cx);
                            this.reload_active_tab(window, cx);
                        })),
                );
            }
            if let Some(target) = target {
                for &(label, executable) in BROWSERS {
                    if !std::path::Path::new(executable).is_file() {
                        continue;
                    }
                    let expected = target.clone();
                    let title = format!("Open in {label}");
                    actions = actions.child(
                        div()
                            .id(label)
                            .role(Role::Button)
                            .aria_label(title.clone())
                            .cursor_pointer()
                            .child(title)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.handoff_target().as_ref() != Some(&expected) {
                                    return;
                                }
                                this.dismiss_overlay(None, window, cx);
                                match Command::new(executable)
                                    .arg(expected.2.as_str())
                                    .stdin(Stdio::null())
                                    .stdout(Stdio::null())
                                    .stderr(Stdio::null())
                                    .spawn()
                                {
                                    Ok(mut child) => {
                                        std::thread::spawn(move || {
                                            let _ = child.wait();
                                        });
                                    }
                                    Err(_) => this.show_toast(
                                        "Could not start the selected browser",
                                        window,
                                        cx,
                                    ),
                                }
                            })),
                    );
                }
            }
        }
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .text_size(px(theme.text_meta()))
            .text_color(rgb(theme.secondary))
            .when_some(problem, |el, issue| el.child(issue.details()))
            .when(show, |el| el.child(actions.text_color(rgb(theme.accent))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handoff_is_limited_to_ordinary_page_urls() {
        for s in [
            "blob:https://x.com/id",
            "file:///archive",
            "omasium://start",
            "https://a:b@example.com",
            "--help",
        ] {
            assert!(handoff_url(s).is_none());
        }
        let post = "https://x.com/example/status/1?display=full";
        assert_eq!(handoff_url(post).unwrap().as_str(), post);
    }
    #[test]
    fn capability_bits_do_not_determine_the_reason_for_a_network_failure() {
        let problem = MediaProblem::from_code(2, false, true).unwrap().details();
        assert!(
            problem.contains("network")
                && problem.contains("H.264 unavailable")
                && problem.contains("AAC available")
        );
        assert!(MediaProblem::from_code(1, false, false).is_none());
    }
}

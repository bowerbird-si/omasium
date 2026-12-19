//! Browser-owned inspect picker. Only an explicit preview action may write to
//! the clipboard or insert a single line into the existing agent terminal.
use super::*;
use gpui::{PromptButton, PromptLevel};
use serde::Deserialize;

#[derive(Deserialize)]
struct Element {
    tag: String,
    display: String,
    position: String,
    width: f64,
    height: f64,
    font: f64,
    color: String,
}

fn summary(value: &serde_json::Value) -> Option<String> {
    let item: Element = serde_json::from_value(value.clone()).ok()?;
    // Treat everything from the renderer as untrusted, even computed values.
    for token in [&item.tag, &item.display, &item.position] {
        if token.is_empty()
            || token.len() > 32
            || !token
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'-' || b.is_ascii_digit())
        {
            return None;
        }
    }
    if [item.width, item.height, item.font]
        .iter()
        .any(|n| !n.is_finite() || !(0.0..=1_000_000.0).contains(n))
        || item.width == 0.0
        || item.height == 0.0
    {
        return None;
    }
    let color = item
        .color
        .strip_prefix("rgb(")
        .and_then(|s| s.strip_suffix(')'))
        .and_then(|s| {
            s.split(',')
                .map(|c| c.trim().parse::<u8>().ok())
                .collect::<Option<Vec<_>>>()
        });
    let mut line = format!(
        "Element {} · {:.1} x {:.1} CSS px · display {} · position {} · font {:.1}px",
        item.tag, item.width, item.height, item.display, item.position, item.font
    );
    if let Some([r, g, b]) = color.as_deref() {
        line.push_str(&format!(" · color #{r:02x}{g:02x}{b:02x}"));
    }
    Some(line)
}

#[derive(Clone, Copy)]
struct Selection {
    view: ViewId,
    document: u64,
    x: i32,
    y: i32,
}

impl Shell {
    pub(crate) fn inspection_document(&self, view: ViewId) -> Option<u64> {
        if self.controller.active_view_id() != Some(view)
            || self.controller.view_is_private(view)
            || self.controller.is_private_workspace_active()
            || self.is_private_step_active()
            || self.is_active_tab_in_reader()
            || !matches!(
                url::Url::parse(self.committed_address()).ok()?.scheme(),
                "https" | "http"
            )
        {
            return None;
        }
        Some(self.active_view()?.document_id())
    }

    pub(crate) fn toggle_agent_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.controller.active_view_id() else {
            return;
        };
        let Some(doc) = self.inspection_document(view) else {
            self.show_toast("Select a regular web page to inspect", window, cx);
            return;
        };
        self.toggle_inspect_picker(window, cx);
        if let Some(drawer) = &mut self.devtools_drawer
            && drawer.inspect_picker_active
        {
            drawer.agent_picker_document = Some(doc);
        }
    }

    fn inspect_summary(
        &self,
        selection: Selection,
        cx: &mut Context<Self>,
    ) -> Option<Task<Option<String>>> {
        let Selection {
            view,
            document,
            x,
            y,
        } = selection;
        if self.inspection_document(view) != Some(document) {
            return None;
        }
        let sender = self.host.as_ref()?.sender();
        let bridge = Arc::clone(&self.cdp_bridge);
        let media = self.active_view()?.media_problem;
        Some(cx.background_spawn(async move {
            let expression = format!(r#"(() => {{
              const node = document.elementFromPoint({x}, {y});
              if (!node || !node.checkVisibility({{opacityProperty:true,visibilityProperty:true}})) return null;
              const rect = node.getBoundingClientRect(), style = getComputedStyle(node);
              return {{tag:node.localName, width:rect.width, height:rect.height, display:style.display,
                      position:style.position, font:parseFloat(style.fontSize), color:style.color}};
            }})()"#);
            let result=bridge.call(&sender,view.raw(),"Runtime.evaluate",
                serde_json::json!({"expression":expression,"returnByValue":true,"silent":true}),
                None,Duration::from_secs(3)).ok()?;
            let mut line=summary(result.pointer("/result/value")?)?;
            if let Some(problem)=media {
                line.push_str(" · ");
                line.push_str(problem.message);
            }
            Some(line)
        }))
    }

    pub(crate) fn inspect_for_agent(
        &mut self,
        view: ViewId,
        document: u64,
        x: i32,
        y: i32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selection = Selection {
            view,
            document,
            x,
            y,
        };
        let Some(probe) = self.inspect_summary(selection, cx) else {
            self.show_toast("The selected page is unavailable", window, cx);
            return;
        };
        cx.spawn_in(window, async move |this, cx| {
            let Some(line) = probe.await else {
                let _ = this.update_in(cx, |shell, window, cx| {
                    shell.show_toast("No visible element at that point", window, cx)
                });
                return;
            };
            let Ok(Some((prompt, destination))) = this.update_in(cx, |shell, window, cx| {
                if shell.inspection_document(view) != Some(document) {
                    return None;
                }
                let destination = shell.agent_tab.input_destination();
                let mut buttons = vec![PromptButton::cancel("Cancel"), PromptButton::ok("Copy")];
                if let Some((_, name)) = &destination {
                    buttons.push(PromptButton::new(format!("Insert into {name}")));
                }
                Some((
                    window.prompt(
                        PromptLevel::Info,
                        "Inspect to Agent",
                        Some(&line),
                        &buttons,
                        cx,
                    ),
                    destination,
                ))
            }) else {
                return;
            };
            let Ok(answer @ (1 | 2)) = prompt.await else {
                return;
            };
            let Ok(Some(recheck)) =
                this.update_in(cx, |shell, _, cx| shell.inspect_summary(selection, cx))
            else {
                return;
            };
            let fresh = recheck.await;
            let _ = this.update_in(cx, |shell, window, cx| {
                if shell.inspection_document(view) != Some(document)
                    || fresh.as_ref() != Some(&line)
                {
                    shell.show_toast("The element changed. Inspect it again.", window, cx);
                    return;
                }
                if answer == 1 {
                    cx.write_to_clipboard(ClipboardItem::new_string(line));
                    shell.show_toast("Copied element details", window, cx);
                } else if destination.is_some()
                    && shell.agent_tab.input_destination() == destination
                {
                    shell.write_agent_input(line.as_bytes());
                    shell.show_toast("Inserted into Agent. Review before submitting.", window, cx);
                } else {
                    shell.show_toast("The selected agent is no longer available", window, cx);
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_bounded_line_of_element_geometry_and_styles_can_reach_the_agent() {
        let mut data = serde_json::json!({"tag":"input","value":"private","display":"block","position":"relative",
            "width":44,"height":18.52,"font":13,"color":"rgb(0, 128, 255)"});
        assert_eq!(
            summary(&data).as_deref(),
            Some(
                "Element input · 44.0 x 18.5 CSS px · display block · position relative · font 13.0px · color #0080ff"
            )
        );
        data["color"] = serde_json::json!("untrusted\n");
        assert!(!summary(&data).unwrap().contains('\n'));
        for bad in ["input\r", "x\u{1b}", "input\n", "hidden content", ""] {
            data["tag"] = serde_json::json!(bad);
            assert!(summary(&data).is_none());
        }
    }
}

//! Resolve validated Lua overrides against the current window at event time.
//! GPUI's built-in input bindings remain registered once for the lifetime of the app.
use super::*;

fn chord(key: &gpui::Keystroke) -> Option<String> {
    let m = key.modifiers;
    let base = match key.key.as_str() {
        ">" if m.shift => ".",
        "?" if m.shift => "/",
        "|" if m.shift => "\\",
        other => other,
    };
    let mut raw = String::new();
    for (enabled, name) in [
        (m.platform, "Super+"),
        (m.control, "Ctrl+"),
        (m.alt, "Alt+"),
        (m.shift, "Shift+"),
    ] {
        if enabled {
            raw.push_str(name);
        }
    }
    raw.push_str(base);
    omasium_config::parse_chord(&raw)
        .ok()
        .map(|k| k.canonical_string())
}

pub fn install(cx: &mut App) {
    cx.intercept_keystrokes(|event, window, cx| {
        if window.has_active_prompt()
            || matches!(
                event.input_preference,
                gpui::InputPreference::CharacterInput
            )
        {
            return;
        }
        let key = &event.keystroke;
        if !key.modifiers.control
            && !key.modifiers.alt
            && !key.modifiers.platform
            && key.key.len() == 1
        {
            return;
        }
        let Some(chord) = chord(key) else {
            return;
        };
        let Some(shell) = cx.try_global::<OpenBrowserWindows>().and_then(|reg| {
            reg.entries
                .iter()
                .find(|(h, _)| h.window_id() == window.window_handle().window_id())
                .and_then(|(_, w)| w.upgrade())
        }) else {
            return;
        };
        let this = shell.read(cx);
        if this.chrome.overlay.is_some()
            || this.editing(window, cx)
            || this.is_right_panel_text_focused(window, cx)
        {
            return;
        }
        let config = this.config_manager.active();
        let host = host_from_url(this.committed_address());
        let passthrough = config
            .config
            .sites
            .get(&host)
            .is_some_and(|s| s.passthrough.contains(&chord))
            || (chord == "Ctrl+K" && this.is_ctrl_k_passthrough_active());
        let action = config.config.keys.get(&chord).cloned();
        if passthrough
            || (action.is_none() && config.provenance.contains_key(&format!("keys.{chord}")))
        {
            this.page_input
                .clone()
                .update(cx, |page, _| page.pass_shortcut(key, window));
            cx.stop_propagation();
            return;
        }
        let Some(action) = action else {
            return;
        };
        if !config.user_bound_keys.contains(&chord)
            && !matches!(
                action.as_str(),
                "tab.detach"
                    | "tab.attach"
                    | "tab.split"
                    | "tab.unsplit"
                    | "tab.flip_split"
                    | "tab.swap_panes"
                    | "tab.focus_pane_prev"
                    | "tab.focus_pane_next"
                    | "workspace.prev"
                    | "workspace.next"
                    | "tab.lend"
            )
        {
            return;
        }
        shell.update(cx, |shell, cx| {
            shell.execute_palette_command(&action, window, cx)
        });
        cx.stop_propagation();
    })
    .detach();
}

impl Shell {
    pub fn run_user_command(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cmd) = self.config_manager.config().commands.get(name).cloned() else {
            self.show_toast("Command no longer exists", window, cx);
            return;
        };
        let Some(action) = cmd.action.as_deref().filter(|a| !a.starts_with("user.")) else {
            self.show_toast("This command needs a supported workflow runner", window, cx);
            return;
        };
        if cmd.args.is_empty() {
            self.execute_palette_command(action, window, cx);
            return;
        }
        let url = cmd
            .args
            .get("url")
            .and_then(|a| a.as_str())
            .and_then(Page::resolve);
        if cmd.args.len() == 1
            && let Some(page) = url
        {
            match action {
                "tab.open" => self.open_page_in_new_tab(page, window, cx),
                "window.new" | "window.open" => self.open_new_browser_window(Some(page), cx),
                "peek.open" => self.open_peek_window(Some(page.address().to_owned()), cx),
                "tab.open_beside" => self.split_command(Some(page.address()), window, cx),
                _ => self.show_toast("This command does not accept a URL", window, cx),
            }
        } else {
            self.show_toast("Invalid or unsupported command arguments", window, cx);
        }
    }

    pub fn split_command(
        &mut self,
        url: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let effects = if let Some(url) = url {
            self.controller
                .open_url_in_split_view(url)
                .map(|(_, fx)| fx)
        } else if let Some(other) = self
            .controller
            .state()
            .window(self.controller.window_id())
            .and_then(|w| {
                w.mru_tabs
                    .iter()
                    .chain(&w.tabs)
                    .find(|&&id| Some(id) != self.controller.active_tab_id())
                    .copied()
            })
        {
            self.controller.open_tab_in_split_view(other)
        } else {
            self.show_toast("Open a second tab to split the view", window, cx);
            return;
        };
        match effects {
            Ok(fx) => {
                self.apply_engine_effects(fx, window, cx);
                self.sync_active_native_page(window, cx);
                self.controller.save_session_snapshot();
                cx.notify();
            }
            Err(err) => self.show_toast(format!("Cannot split view: {err}"), window, cx),
        }
    }
}

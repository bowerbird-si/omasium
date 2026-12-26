//! Recovery runs before any shell, browser helper or broker starts.
use super::*;
use omasium_store::Store;
use std::process::{Command, ExitStatus};

pub(super) fn safe_mode() -> std::io::Result<ExitStatus> {
    let dir = tempfile::Builder::new().prefix("omasium-safe-").tempdir()?;
    let mut cmd = Command::new(std::env::current_exe()?);
    for name in [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
    ] {
        cmd.env(name, dir.path().join(name));
    }
    cmd.env("OMASIUM_DISABLE_BROKER", "1")
        .env("OMASIUM_SAFE_MODE", "1")
        .env("OMASIUM_EPHEMERAL_CEF", "1")
        .env_remove("OMASIUM_CEF_ROOT_CACHE")
        .env_remove("OMASIUM_PREVIEW_PASSKEY")
        .args(["--fresh-session", "--software"])
        .status()
}

struct Picker {
    latest: Vec<(String, String)>,
    previous: Vec<(String, String)>,
    show_previous: bool,
    selected: BTreeSet<String>,
    mode: RenderPreference,
    focus: FocusHandle,
    error: Option<String>,
}

fn count(n: usize, label: &str) -> String {
    format!("{n} {label}{}", if n == 1 { "" } else { "s" })
}

fn rows(groups: Vec<omasium_store::SessionSnapshot>) -> Vec<(String, String)> {
    groups
        .iter()
        .enumerate()
        .filter_map(|(i, g)| {
            let id = session::group_id(g).ok()?;
            Some((
                id,
                format!(
                    "Window {}   ·   {}   ·   {}   ·   {}",
                    i + 1,
                    count(g.tabs.len(), "tab"),
                    count(g.workspaces.len().max(1), "workspace"),
                    count(g.pins.len() + g.global_pins.len(), "pin")
                ),
            ))
        })
        .collect()
}

impl Picker {
    fn select_all(&mut self) {
        let rows = if self.show_previous {
            &self.previous
        } else {
            &self.latest
        };
        self.selected = rows.iter().map(|(id, _)| id.clone()).collect();
    }
    fn launch(&self, fresh: bool, window: &mut Window, cx: &mut Context<Self>) {
        let startup = if fresh {
            Startup::Fresh
        } else if self.selected.is_empty() {
            return;
        } else if self.show_previous {
            Startup::Selected(self.selected.clone())
        } else {
            Startup::Latest(self.selected.clone())
        };
        let primary = start_session(startup, self.mode, cx);
        open_omasium_window(
            Page::Start,
            Vec::new(),
            None,
            true,
            self.mode,
            None,
            WindowMode::Browser,
            primary,
            Completion {
                picker: Some(window.window_handle()),
                ..Default::default()
            },
            cx,
        );
    }
}

impl Render for Picker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<Theme>().clone();
        let accent = theme.accent;
        let field = theme.field;
        let hover = theme.selection;
        let button = move |id: &'static str, label: String, active: bool| {
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(label.clone())
                .cursor_pointer()
                .px(px(13.))
                .py(px(9.))
                .rounded(px(7.))
                .bg(rgb(if active { accent } else { field }))
                .text_color(rgb(if active { field } else { theme.foreground }))
                .hover(move |d| d.bg(rgb(hover)).text_color(rgb(theme.foreground)))
                .child(label)
        };
        let mut list = div()
            .id("restore-windows")
            .flex()
            .flex_col()
            .gap(px(5.))
            .min_h_0()
            .overflow_y_scroll();
        let items = if self.show_previous {
            &self.previous
        } else {
            &self.latest
        };
        if items.is_empty() {
            list = list.child("No windows saved for this session.");
        }
        for (i, (id, label)) in items.iter().enumerate() {
            let selected = self.selected.contains(id);
            let id = id.clone();
            list = list.child(
                div()
                    .id(("window", i))
                    .role(Role::CheckBox)
                    .aria_toggled(selected)
                    .aria_label(label.clone())
                    .cursor_pointer()
                    .px(px(14.))
                    .py(px(11.))
                    .rounded(px(6.))
                    .bg(rgb(field))
                    .text_color(rgb(if selected { accent } else { theme.secondary }))
                    .hover(move |d| d.bg(rgb(hover)))
                    .child(format!("{}    {label}", if selected { "☑" } else { "☐" }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.selected.remove(&id) {
                            this.selected.insert(id.clone());
                        }
                        cx.notify();
                    })),
            );
        }
        let count = self.selected.len();
        div().track_focus(&self.focus).size_full().flex().flex_col().items_center().justify_center()
            .bg(rgb(theme.background)).text_color(rgb(theme.foreground)).text_size(px(14.)).p(px(20.))
            .on_key_down(cx.listener(|this,k:&KeyDownEvent,window,cx|match k.keystroke.key.as_str() {
                "escape"=>window.remove_window(),
                "enter"=>this.launch(false,window,cx),
                digit=>{
                    let rows=if this.show_previous {&this.previous} else {&this.latest};
                    if let Ok(n)=digit.parse::<usize>() && let Some((id,_))=rows.get(n.wrapping_sub(1)) {
                        if !this.selected.remove(id) {this.selected.insert(id.clone());}
                        cx.notify();
                    }
                }
            }))
            .child(div().w_full().max_w(px(560.)).max_h_full().flex().flex_col().gap(px(15.))
                .child(div().text_size(px(24.)).font_weight(FontWeight::SEMIBOLD).child("Recover windows"))
                .child(div().text_color(rgb(theme.secondary)).child("Click or use 1–9 to select windows. Enter restores them. Esc cancels."))
                .child(div().flex().gap(px(8.))
                    .child(button("latest","Last session".into(),!self.show_previous).on_click(cx.listener(|this,_,_,cx|{this.show_previous=false;this.select_all();cx.notify();})))
                    .child(button("previous","Previous checkpoint".into(),self.show_previous).on_click(cx.listener(|this,_,_,cx|{this.show_previous=true;this.select_all();cx.notify();}))))
                .child(list)
                .child(div().flex().flex_wrap().gap(px(8.))
                    .child(button("restore",format!("Restore selected ({count})"),count>0).on_click(cx.listener(|this,_,win,cx|this.launch(false,win,cx))))
                    .child(button("fresh","Start fresh".into(),false).on_click(cx.listener(|this,_,win,cx|this.launch(true,win,cx))))
                    .child(button("safe","Safe mode".into(),false).on_click(cx.listener(|this,_,win,cx|{
                        match std::env::current_exe().and_then(|exe| Command::new(exe).arg("--safe-mode").spawn()) {
                            Ok(_)=>win.remove_window(),
                            Err(e)=>{this.error=Some(e.to_string());cx.notify();}
                        }
                    }))))
                .child(div().text_color(rgb(theme.secondary)).child("Safe mode uses a temporary profile, software rendering and no extensions or agent access."))
                .when_some(self.error.clone(),|d,e|d.child(div().text_color(rgb(theme.danger)).child(e))))
    }
}

pub(super) fn show(mode: RenderPreference, cx: &mut App) {
    let path = shell::cef_engine::default_store_path().expect("profile guard");
    let latest = rows(Store::read_latest_windows(&path).unwrap_or_default());
    let previous = rows(
        Store::read_recovery(&path)
            .ok()
            .flatten()
            .unwrap_or_default(),
    );
    let options = WindowOptions {
        app_id: Some("omasium".into()),
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            gpui::size(px(660.), px(510.)),
            cx,
        ))),
        ..Default::default()
    };
    let opening = cx.open_window(options, move |window, cx| {
        window.set_window_title("Recover windows — Omasium");
        cx.new(|cx| {
            let focus = cx.focus_handle();
            focus.focus(window, cx);
            let mut picker = Picker {
                show_previous: latest.is_empty(),
                latest,
                previous,
                selected: BTreeSet::new(),
                mode,
                focus,
                error: None,
            };
            picker.select_all();
            picker
        })
    });
    cx.spawn(async move |_cx| {
        opening.await.expect("open recovery window");
    })
    .detach();
}

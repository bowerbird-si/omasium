//! Browser-owned navigation and one software surface. The page never paints
//! above the viewport or receives keystrokes while the address is being edited.
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    Context, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, MouseButton, Pixels, Point,
    RenderImage, Role, Task, Window, canvas, div, prelude::*, px, rgb,
};
use gpui_base::input::Input as Address;
use omasium::{Control, Input, Pointer, Route, Update, Viewport};

use super::{Back, Close, Forward, Page, Reload, Shell, Theme, engine};

const BAR: f32 = 42.;

fn viewport(window: &Window) -> Viewport {
    let size = window.viewport_size();
    Viewport {
        width: f32::from(size.width).round().max(1.) as i32,
        height: (f32::from(size.height) - BAR).round().max(1.) as i32,
        scale: window.scale_factor(),
    }
}

pub(super) struct Live {
    session: Option<engine::Session>,
    // Dropping this task disconnects stale notifications before a replacement
    // helper can start numbering its own documents from one.
    listener: Option<Task<()>>,
    viewport: Viewport,
    document: u64,
    image: Option<Arc<RenderImage>>,
    title: String,
    busy: bool,
    back: bool,
    forward: bool,
    error: Option<String>,
    started: Instant,
}

impl Live {
    pub fn connected(&self) -> bool {
        self.session.is_some()
    }

    fn set_image(&mut self, next: Option<Arc<RenderImage>>, window: &mut Window) {
        if let Some(old) = std::mem::replace(&mut self.image, next) {
            let _ = window.drop_image(old);
        }
    }

    fn fail(&mut self, error: String, window: &mut Window) {
        eprintln!("omasium: tab 1 document {} · {error}", self.document);
        self.error = Some(error);
        self.busy = false;
        self.set_image(None, window);
    }
}

impl Shell {
    pub(super) fn committed_address(&self) -> &'static str {
        if self.live.as_ref().is_some_and(|l| l.document == 0) {
            ""
        } else {
            self.page.address()
        }
    }

    pub(super) fn close_browser(&mut self, window: &mut Window) {
        if let Some(mut live) = self.live.take() {
            live.set_image(None, window);
        }
    }

    pub(super) fn start_browser(
        &mut self,
        route: Route,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_browser(window);
        let mut live = Live {
            session: None,
            listener: None,
            viewport: viewport(window),
            document: 0,
            image: None,
            title: String::new(),
            busy: true,
            back: false,
            forward: false,
            error: None,
            started: Instant::now(),
        };
        match engine::Session::start(route, live.viewport) {
            Ok((session, rx)) => {
                live.session = Some(session);
                live.listener = Some(cx.spawn_in(window, async move |this, cx| {
                    while let Ok(message) = rx.recv().await {
                        if this
                            .update_in(cx, |shell, window, cx| {
                                shell.update_page(message, window, cx)
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    let _ = this.update_in(cx, |shell, window, cx| {
                        if let Some(live) = &mut shell.live {
                            live.session.take();
                            live.fail("Browser engine disconnected".into(), window);
                            cx.notify();
                        }
                    });
                }));
            }
            Err(error) => live.fail(error.to_string(), window),
        }
        self.live = Some(live);
    }

    fn update_page(
        &mut self,
        message: engine::Message,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(live) = &mut self.live else { return };
        let event = message.event;
        if event.document < live.document {
            return;
        }
        match event.kind {
            Update::Committed(route) => {
                live.document = event.document;
                self.page = Page::Web(route);
                live.title.clear();
                live.error = None;
                live.set_image(None, window);
                eprintln!(
                    "omasium: tab 1 document {} · committed {}",
                    event.document,
                    route.url()
                );
                window.set_window_title("omasium");
                if !self.editing(window, cx) {
                    self.restore_address(window, cx);
                }
            }
            Update::Failed(reason) => live.fail(reason, window),
            Update::RendererExited(code) => {
                live.fail(format!("Page renderer exited ({code})"), window)
            }
            Update::Loading {
                busy,
                back,
                forward,
            } => {
                live.busy = busy;
                live.back = back;
                live.forward = forward;
            }
            Update::Title(title) => {
                if event.document != live.document || live.error.is_some() {
                    return;
                }
                window.set_window_title(&format!("{title} — omasium"));
                live.title = title;
            }
            Update::Paint {
                viewport,
                width,
                height,
            } => {
                if event.document != live.document
                    || viewport != live.viewport
                    || live.error.is_some()
                {
                    return;
                }
                // GPUI's RenderImage stores BGRA, matching CEF's software output.
                let Some(image) = image::RgbaImage::from_raw(width, height, message.pixels) else {
                    return;
                };
                if live.image.is_none() {
                    eprintln!(
                        "omasium: tab 1 document {} · first frame {width}×{height} at {} ms",
                        live.document,
                        live.started.elapsed().as_millis()
                    );
                }
                live.set_image(
                    Some(Arc::new(RenderImage::new([image::Frame::new(image)]))),
                    window,
                );
            }
        }
        cx.notify();
    }

    pub(super) fn send(&self, command: Control) {
        if let Some(session) = self.live.as_ref().and_then(|l| l.session.as_ref()) {
            session.send(&command);
        }
    }

    fn navigate(&mut self, command: Control, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(command, Control::Reload)
            && self.live.as_ref().is_some_and(|l| !l.connected())
            && let Page::Web(route) = self.page
        {
            self.start_browser(route, window, cx);
        } else {
            self.send(command);
        }
        self.restore_address(window, cx);
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn input(&self, input: Input) {
        if let Some(live) = &self.live
            && live.image.is_some()
            && live.error.is_none()
        {
            self.send(Control::Input(live.document, input));
        }
    }

    fn tab(&mut self, reverse: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing(window, cx) {
            self.focus.focus(window, cx);
        } else {
            self.input(Input::Key {
                key: "tab".into(),
                text: String::new(),
                down: true,
                modifiers: flags(Modifiers {
                    shift: reverse,
                    ..Default::default()
                }),
            });
        }
    }

    fn key(&self, key: &Keystroke, down: bool, window: &Window) {
        if !self.focus.is_focused(window) {
            return;
        }
        let text = match key.key.as_str() {
            "enter" => "\r".into(),
            "space" => " ".into(),
            _ => key
                .key_char
                .clone()
                .filter(|s| !s.chars().any(char::is_control))
                .unwrap_or_default(),
        };
        self.input(Input::Key {
            key: key.key.clone(),
            text,
            down,
            modifiers: flags(key.modifiers),
        });
    }

    fn pointer(&self, pos: Point<Pixels>, modifiers: Modifiers, pressed: bool, action: Pointer) {
        self.input(Input::Pointer {
            x: f32::from(pos.x) as i32,
            y: (f32::from(pos.y) - BAR) as i32,
            modifiers: flags(modifiers) | (u32::from(pressed) << 4),
            action,
        });
    }

    fn page_surface(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let live = self.live.as_ref().unwrap();
        let image = live.image.clone();
        div()
            .id("web-view")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                    this.focus.focus(window, cx);
                    this.send(Control::Focus(true));
                    this.pointer(
                        event.position,
                        event.modifiers,
                        true,
                        Pointer::Left {
                            up: false,
                            count: event.click_count as i32,
                        },
                    );
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseUpEvent, _, _| {
                    this.pointer(
                        event.position,
                        event.modifiers,
                        false,
                        Pointer::Left {
                            up: true,
                            count: event.click_count as i32,
                        },
                    );
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, _| {
                this.pointer(
                    event.position,
                    event.modifiers,
                    event.dragging(),
                    Pointer::Move,
                );
            }))
            .on_hover(cx.listener(|this, hovered: &bool, _, _| {
                if !hovered {
                    this.pointer(
                        Point::default(),
                        Modifiers::default(),
                        false,
                        Pointer::Leave,
                    );
                }
            }))
            .on_scroll(cx.listener(|this, event: &gpui::ScrollEvent, _, _| {
                let delta = event.delta.pixel_delta(px(40.));
                this.pointer(
                    event.position,
                    event.modifiers,
                    false,
                    Pointer::Scroll {
                        dx: f32::from(delta.x).round() as i32,
                        dy: f32::from(delta.y).round() as i32,
                    },
                );
            }))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        if let Some(image) = image {
                            let _ = window.paint_image(
                                bounds,
                                bounds,
                                Default::default(),
                                image,
                                0,
                                false,
                            );
                        }
                    },
                )
                .size_full(),
            )
    }

    pub(super) fn render_browser(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let size = viewport(window);
        if let Some(live) = &mut self.live
            && live.viewport != size
        {
            live.viewport = size;
            live.set_image(None, window);
            self.send(Control::Resize(size));
        }
        let live = self.live.as_ref().unwrap();
        let editing = self.editing(window, cx);
        let button = |label: &'static str, glyph: &'static str, enabled: bool, action: Control| {
            div()
                .id(label)
                .role(Role::Button)
                .aria_label(label)
                .size(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(18.))
                .text_color(rgb(if enabled {
                    theme.foreground
                } else {
                    theme.border
                }))
                .when(enabled, |button| {
                    button
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(theme.selection)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.navigate(action.clone(), window, cx)
                        }))
                })
                .child(glyph)
        };
        let status = if self.invalid {
            "Local pages only"
        } else if editing {
            "Esc to cancel"
        } else if live.error.is_some() {
            "Reload · Ctrl R"
        } else if live.busy {
            "Loading…"
        } else {
            &live.title
        };
        let bar = div()
            .flex()
            .flex_none()
            .items_center()
            .w_full()
            .h(px(BAR))
            .px(px(8.))
            .border_b_1()
            .border_color(rgb(theme.border))
            .child(button("Back", "←", live.back, Control::Back))
            .child(button("Forward", "→", live.forward, Control::Forward))
            .child(button("Reload", "↻", true, Control::Reload))
            .child(
                div()
                    .ml(px(8.))
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .h(px(28.))
                    .px(px(9.))
                    .bg(rgb(theme.field))
                    .border_1()
                    .border_color(rgb(if self.invalid {
                        theme.sun
                    } else if editing {
                        theme.accent
                    } else {
                        theme.field
                    }))
                    .child(div().text_color(rgb(theme.accent)).child("›"))
                    .child(div().min_w_0().flex_1().child(Address::new(&self.address))),
            )
            .when(size.width > 660, |bar| {
                bar.child(
                    div()
                        .ml(px(16.))
                        .mr(px(6.))
                        .max_w(px(size.width as f32 * 0.4))
                        .truncate()
                        .text_color(rgb(theme.secondary))
                        .child(status.to_string()),
                )
            });
        div()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .key_context("Browser")
            .font_family(theme.font.clone())
            .text_size(px(theme.size.max(13.)))
            .text_color(rgb(theme.foreground))
            .bg(rgb(theme.background))
            .on_action(cx.listener(Self::focus_address))
            .on_action(cx.listener(Self::cancel))
            .on_action(
                cx.listener(|this, _: &super::PageTab, window, cx| this.tab(false, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &super::PageBackTab, window, cx| this.tab(true, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &Back, window, cx| this.navigate(Control::Back, window, cx)),
            )
            .on_action(cx.listener(|this, _: &Forward, window, cx| {
                this.navigate(Control::Forward, window, cx)
            }))
            .on_action(cx.listener(|this, _: &Reload, window, cx| {
                this.navigate(Control::Reload, window, cx)
            }))
            .on_action(|_: &Close, window, _| window.remove_window())
            .on_key_down(
                cx.listener(|this, e: &KeyDownEvent, window, _| {
                    this.key(&e.keystroke, true, window)
                }),
            )
            .on_key_up(
                cx.listener(|this, e: &KeyUpEvent, window, _| {
                    this.key(&e.keystroke, false, window)
                }),
            )
            .child(bar)
            .when(self.invalid && size.width <= 660, |root| {
                root.child(
                    div()
                        .absolute()
                        .top(px(BAR))
                        .right_0()
                        .p(px(8.))
                        .bg(rgb(theme.background))
                        .child("Local pages only"),
                )
            })
            .map(|root| {
                if let Some(error) = &live.error {
                    root.child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap(px(12.))
                            .p(px(20.))
                            .child(error.clone())
                            .child(
                                div()
                                    .id("retry")
                                    .role(Role::Button)
                                    .cursor_pointer()
                                    .text_color(rgb(theme.accent))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.navigate(Control::Reload, window, cx)
                                    }))
                                    .child("Reload page · Ctrl R"),
                            ),
                    )
                } else {
                    root.child(self.page_surface(cx))
                }
            })
    }
}

// Chromium event flags. The window executable has no libcef dependency.
fn flags(modifiers: Modifiers) -> u32 {
    (u32::from(modifiers.shift) << 1)
        | (u32::from(modifiers.control) << 2)
        | (u32::from(modifiers.alt) << 3)
}

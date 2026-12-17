//! Browser-owned navigation and one software surface. The page never paints
//! above the viewport or receives keystrokes while the address is being edited.
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    Bounds, Context, KeyDownEvent, KeyUpEvent, Modifiers, MouseButton, Pixels, Point, RenderImage,
    Role, Task, Window, canvas, div, point, prelude::*, px, rgb, size,
};
use gpui_base::input::Input as Address;
use omasium::{
    Control, Input, PageBounds, PageLayout, Pointer, Route, ScaleMode, Update, is_incomplete_bgra,
};

use super::page_input::{
    self, PAGE_KEY_CONTEXT, PageCopy, PageCut, PagePaste, PagePastePlain, PageRedo, PageSelectAll,
    PageUndo,
};
use super::{Back, Close, Forward, Page, Reload, Shell, Theme, ZoomIn, ZoomOut, ZoomReset, engine};

const BAR: f32 = 42.;

fn initial_layout(window: &Window) -> PageLayout {
    let viewport = window.viewport_size();
    let width = f32::from(viewport.width).max(1.);
    let height = (f32::from(viewport.height) - BAR).max(1.);
    PageLayout::new(
        1,
        PageBounds::new(0., BAR, width, height),
        window.scale_factor(),
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct FrameMeta {
    document: u64,
    layout_revision: u64,
    scale: f32,
    scale_mode: ScaleMode,
    width: u32,
    height: u32,
}

#[derive(Clone)]
struct PresentedFrame {
    image: Arc<RenderImage>,
    meta: FrameMeta,
}

struct PaintSnapshot {
    slot: PageBounds,
    frame: PresentedFrame,
}

/// Geometry, document, and frame-presentation state machine kept free of GPUI
/// handles so transitions can be unit tested directly.
#[derive(Debug)]
struct SurfaceState {
    layout: PageLayout,
    measured_once: bool,
    document: u64,
    presented: Option<FrameMeta>,
    zoom_level: f64,
    error: Option<String>,
}

impl SurfaceState {
    fn new(layout: PageLayout) -> Self {
        Self {
            layout,
            measured_once: false,
            document: 0,
            presented: None,
            zoom_level: 0.0,
            error: None,
        }
    }

    /// Update measured page bounds and output scale. Retains any existing
    /// frame for the same document so GPUI can clip it to the new slot while
    /// awaiting pixels for the new revision.
    fn measure(&mut self, measured: PageBounds, scale: f32) -> Option<PageLayout> {
        if measured.is_empty() {
            return None;
        }
        self.measured_once = true;
        let next = self.layout.next(measured, scale)?;
        self.layout = next;
        Some(next)
    }

    fn commit(&mut self, document: u64) {
        self.document = document;
        self.error = None;
        self.presented = None;
    }

    fn fail(&mut self, error: String) {
        self.error = Some(error);
        self.presented = None;
    }

    fn accept_paint(&mut self, document: u64, meta: FrameMeta, pixels: &[u8]) -> bool {
        if document == 0
            || document != self.document
            || meta.layout_revision != self.layout.revision
            || self.error.is_some()
            || self
                .layout
                .classify_paint(meta.width, meta.height)
                .is_none()
            || is_incomplete_bgra(pixels, meta.width, meta.height)
        {
            return false;
        }
        self.presented = Some(meta);
        true
    }

    /// True only when the displayed pixels match the active document and
    /// current layout revision. Pointer clicks are inhibited while false.
    fn is_geometry_synced(&self) -> bool {
        self.error.is_none()
            && self.document > 0
            && self.presented.is_some_and(|frame| {
                frame.document == self.document && frame.layout_revision == self.layout.revision
            })
    }

    fn can_display_retained(&self) -> bool {
        self.error.is_none()
            && self.document > 0
            && self
                .presented
                .is_some_and(|frame| frame.document == self.document)
    }
}

pub(super) struct Live {
    session: Option<engine::Session>,
    // Dropping this task disconnects stale notifications before a replacement
    // helper can start numbering its own documents from one.
    listener: Option<Task<()>>,
    surface: SurfaceState,
    image: Option<Arc<RenderImage>>,
    logged_revision: u64,
    logged_fallback_revision: u64,
    title: String,
    busy: bool,
    back: bool,
    forward: bool,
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

    fn clear_surface(&mut self, window: &mut Window) {
        self.surface.presented = None;
        self.set_image(None, window);
    }

    fn fail(&mut self, error: String, window: &mut Window) {
        eprintln!(
            "omasium: tab 1 document {} · {error}",
            self.surface.document
        );
        self.surface.fail(error);
        self.busy = false;
        self.set_image(None, window);
    }

    fn presented_frame(&self) -> Option<PresentedFrame> {
        if !self.surface.can_display_retained() {
            return None;
        }
        Some(PresentedFrame {
            image: self.image.clone()?,
            meta: self.surface.presented?,
        })
    }
}

impl Shell {
    pub(super) fn committed_address(&self) -> &'static str {
        if self.live.as_ref().is_some_and(|l| l.surface.document == 0) {
            ""
        } else {
            self.page.address()
        }
    }

    pub(super) fn focus_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .live
            .as_ref()
            .is_some_and(|l| l.surface.error.is_none())
        {
            self.page_input.update(cx, |p, cx| p.focus_page(window, cx));
        } else {
            self.focus.focus(window, cx);
        }
    }

    pub(super) fn close_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.page_input.update(cx, |p, _| p.detach_sink());
        if let Some(mut live) = self.live.take() {
            live.clear_surface(window);
        }
    }

    pub(super) fn start_browser(
        &mut self,
        route: Route,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_browser(window, cx);
        let layout = initial_layout(window);
        let mut live = Live {
            session: None,
            listener: None,
            surface: SurfaceState::new(layout),
            image: None,
            logged_revision: 0,
            logged_fallback_revision: 0,
            title: String::new(),
            busy: true,
            back: false,
            forward: false,
            started: Instant::now(),
        };
        match engine::Session::start(route, layout) {
            Ok((session, rx)) => {
                let sender = session.sender();
                self.page_input.update(cx, |p, _| {
                    p.attach_sink(Rc::new(move |cmd| sender.send(&cmd)));
                });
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
                        shell
                            .page_input
                            .update(cx, |p, cx| p.on_document_invalidated(window, cx));
                        if let Some(live) = &mut shell.live {
                            live.session.take();
                            live.fail("Browser engine disconnected".into(), window);
                        }
                        if !shell.editing(window, cx) {
                            shell.focus.focus(window, cx);
                        }
                        cx.notify();
                    });
                }));
            }
            Err(error) => live.fail(error.to_string(), window),
        }
        self.live = Some(live);
    }

    fn measure_page(&mut self, measured: PageBounds, scale: f32) -> Option<PaintSnapshot> {
        let next = self.live.as_mut()?.surface.measure(measured, scale);
        if let Some(layout) = next {
            self.send(Control::Resize(layout));
        }
        let live = self.live.as_ref()?;
        let frame = live.presented_frame()?;
        Some(PaintSnapshot {
            slot: live.surface.layout.snapped,
            frame,
        })
    }

    fn update_page(
        &mut self,
        message: engine::Message,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(live) = &mut self.live else { return };
        let event = message.event;
        if event.document < live.surface.document {
            return;
        }
        match event.kind {
            Update::Committed(route) => {
                live.surface.commit(event.document);
                live.logged_revision = 0;
                live.logged_fallback_revision = 0;
                self.page = Page::Web(route);
                live.title.clear();
                live.set_image(None, window);
                eprintln!(
                    "omasium: tab 1 document {} · committed {}",
                    event.document,
                    route.url()
                );
                window.set_window_title("omasium");
                self.page_input.update(cx, |p, cx| {
                    p.on_document_committed(event.document, window, cx)
                });
                if !self.editing(window, cx) {
                    self.restore_address(window, cx);
                    self.focus_page(window, cx);
                }
            }
            Update::Failed(reason) => {
                live.fail(reason, window);
                self.page_input
                    .update(cx, |p, cx| p.on_document_invalidated(window, cx));
                if !self.editing(window, cx) {
                    self.focus.focus(window, cx);
                }
            }
            Update::RendererExited(code) => {
                live.fail(format!("Page renderer exited ({code})"), window);
                self.page_input
                    .update(cx, |p, cx| p.on_document_invalidated(window, cx));
                if !self.editing(window, cx) {
                    self.focus.focus(window, cx);
                }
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
                if event.document != live.surface.document || live.surface.error.is_some() {
                    return;
                }
                window.set_window_title(&format!("{title} — omasium"));
                live.title = title;
            }
            Update::Paint {
                layout_revision,
                scale,
                scale_mode,
                width,
                height,
                ..
            } => {
                let meta = FrameMeta {
                    document: event.document,
                    layout_revision,
                    scale,
                    scale_mode,
                    width,
                    height,
                };
                if !live
                    .surface
                    .accept_paint(event.document, meta, &message.pixels)
                {
                    return;
                }
                // GPUI's RenderImage stores BGRA, matching CEF's software output.
                let Some(image) = image::RgbaImage::from_raw(width, height, message.pixels) else {
                    return;
                };
                if live.logged_revision != layout_revision {
                    live.logged_revision = layout_revision;
                    eprintln!(
                        "omasium: tab 1 document {} · first frame {width}×{height} at {} ms (rev {layout_revision}, scale {scale}×)",
                        live.surface.document,
                        live.started.elapsed().as_millis()
                    );
                }
                if scale_mode == ScaleMode::FallbackLogical
                    && live.logged_fallback_revision != layout_revision
                {
                    live.logged_fallback_revision = layout_revision;
                    eprintln!(
                        "omasium: tab 1 document {} · scale fallback rev {layout_revision} (requested {scale}× {}×{}, received {width}×{height})",
                        live.surface.document,
                        live.surface.layout.expected_width,
                        live.surface.layout.expected_height
                    );
                }
                live.set_image(
                    Some(Arc::new(RenderImage::new([image::Frame::new(image)]))),
                    window,
                );
                self.page_input.update(cx, |p, _| p.set_ready(true));
            }
            Update::Selection(snapshot) => {
                self.page_input.update(cx, |p, cx| {
                    p.on_selection_changed(event.document, snapshot, window, cx)
                });
            }
            Update::CompositionRange(snapshot) => {
                self.page_input.update(cx, |p, cx| {
                    p.on_composition_range_changed(event.document, snapshot, window, cx)
                });
            }
            Update::TextInputState(mode) => {
                self.page_input.update(cx, |p, cx| {
                    p.on_text_input_mode_changed(event.document, mode, window, cx)
                });
            }
            Update::ClipboardText(text) => {
                self.page_input
                    .update(cx, |p, cx| p.on_clipboard_text(event.document, text, cx));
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
        self.focus_page(window, cx);
        cx.notify();
    }

    fn zoom(&mut self, delta: Option<f64>) {
        let Some(live) = &mut self.live else { return };
        live.surface.zoom_level = match delta {
            Some(step) => (live.surface.zoom_level + step).clamp(-8.0, 9.0),
            None => 0.0,
        };
        let level = live.surface.zoom_level;
        self.send(Control::SetZoom(level));
    }

    fn tab(&mut self, reverse: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing(window, cx) {
            self.focus_page(window, cx);
        } else {
            self.page_input
                .update(cx, |p, _| p.handle_tab(reverse, window));
        }
    }

    fn pointer(&self, pos: Point<Pixels>, modifiers: Modifiers, pressed: bool, action: Pointer) {
        let Some(live) = &self.live else { return };
        if matches!(action, Pointer::Leave) {
            if live.surface.can_display_retained() {
                self.send(Control::Input {
                    document: live.surface.document,
                    layout_revision: live.surface.layout.revision,
                    input: Input::Pointer {
                        x: 0,
                        y: 0,
                        modifiers: page_input::gpui_pointer_modifiers(modifiers, false),
                        action,
                    },
                });
            }
            return;
        }
        // Inhibit page pointer events during a resize or scale change until
        // the presented pixels and hit-test geometry share the same revision.
        if !live.surface.is_geometry_synced() {
            return;
        }
        let (x, y) = match action {
            Pointer::Move => live
                .surface
                .layout
                .pointer_to_view(f32::from(pos.x), f32::from(pos.y)),
            _ => {
                let Some(point) = live
                    .surface
                    .layout
                    .hit_test(f32::from(pos.x), f32::from(pos.y))
                else {
                    return;
                };
                point
            }
        };
        self.send(Control::Input {
            document: live.surface.document,
            layout_revision: live.surface.layout.revision,
            input: Input::Pointer {
                x,
                y,
                modifiers: page_input::gpui_pointer_modifiers(modifiers, pressed),
                action,
            },
        });
    }

    fn page_surface(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let page_input = self.page_input.clone();
        let page_focus = page_input.read(cx).focus_handle();
        let shell = cx.entity().clone();
        div()
            .id("web-view")
            .track_focus(&page_focus)
            .key_context(PAGE_KEY_CONTEXT)
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .on_action(cx.listener(|this, _: &PageCopy, window, cx| {
                this.page_input.update(cx, |p, _| p.copy(window));
            }))
            .on_action(cx.listener(|this, _: &PageCut, window, cx| {
                this.page_input.update(cx, |p, _| p.cut(window));
            }))
            .on_action(cx.listener(|this, _: &PagePaste, window, cx| {
                this.page_input
                    .update(cx, |p, cx| p.paste_from_clipboard(false, window, cx));
            }))
            .on_action(cx.listener(|this, _: &PagePastePlain, window, cx| {
                this.page_input
                    .update(cx, |p, cx| p.paste_from_clipboard(true, window, cx));
            }))
            .on_action(cx.listener(|this, _: &PageSelectAll, window, cx| {
                this.page_input.update(cx, |p, _| p.select_all(window));
            }))
            .on_action(cx.listener(|this, _: &PageUndo, window, cx| {
                this.page_input.update(cx, |p, _| p.undo(window));
            }))
            .on_action(cx.listener(|this, _: &PageRedo, window, cx| {
                this.page_input.update(cx, |p, _| p.redo(window));
            }))
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, window, cx| {
                this.page_input
                    .update(cx, |p, cx| p.handle_key_down(e, window, cx));
            }))
            .on_key_up(cx.listener(|this, e: &KeyUpEvent, window, cx| {
                this.page_input
                    .update(cx, |p, _| p.handle_key_up(e, window));
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                    this.focus_page(window, cx);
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
                    move |bounds, window, cx| {
                        let measured = PageBounds::new(
                            f32::from(bounds.origin.x),
                            f32::from(bounds.origin.y),
                            f32::from(bounds.size.width),
                            f32::from(bounds.size.height),
                        );
                        let scale = window.scale_factor();
                        shell.update(cx, |shell, _| shell.measure_page(measured, scale))
                    },
                    move |_, snapshot, window, cx| {
                        let Some(snapshot) = snapshot else { return };
                        let slot = Bounds {
                            origin: point(px(snapshot.slot.x), px(snapshot.slot.y)),
                            size: size(px(snapshot.slot.width), px(snapshot.slot.height)),
                        };
                        page_input::register_input_handler(
                            &page_input,
                            slot,
                            snapshot.frame.meta.layout_revision,
                            window,
                            cx,
                        );
                        let (img_w, img_h) = PageLayout::image_logical_size(
                            snapshot.frame.meta.width,
                            snapshot.frame.meta.height,
                            snapshot.frame.meta.scale,
                            snapshot.frame.meta.scale_mode,
                        );
                        let image_bounds = Bounds {
                            origin: slot.origin,
                            size: size(px(img_w), px(img_h)),
                        };
                        let _ = window.paint_image(
                            slot,
                            image_bounds,
                            Default::default(),
                            snapshot.frame.image,
                            0,
                            false,
                        );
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
        let viewport_width = f32::from(window.viewport_size().width).round().max(1.) as i32;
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
        } else if live.surface.error.is_some() {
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
            .when(viewport_width > 660, |bar| {
                bar.child(
                    div()
                        .ml(px(16.))
                        .mr(px(6.))
                        .max_w(px(viewport_width as f32 * 0.4))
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
            .on_action(cx.listener(|this, _: &ZoomIn, _, _| this.zoom(Some(0.5))))
            .on_action(cx.listener(|this, _: &ZoomOut, _, _| this.zoom(Some(-0.5))))
            .on_action(cx.listener(|this, _: &ZoomReset, _, _| this.zoom(None)))
            .on_action(|_: &Close, window, _| window.remove_window())
            .child(bar)
            .when(self.invalid && viewport_width <= 660, |root| {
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
                if let Some(error) = &live.surface.error {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn opaque_frame(width: u32, height: u32) -> Vec<u8> {
        let count = (width * height) as usize;
        let mut buf = Vec::with_capacity(count * 4);
        for _ in 0..count {
            buf.extend_from_slice(&[0xeb, 0xf3, 0xf6, 0xff]);
        }
        buf
    }

    #[test]
    fn resize_retains_same_document_frame_but_inhibits_clicks_until_synced() {
        let layout = PageLayout::new(1, PageBounds::new(0.0, 42.0, 10.0, 8.0), 1.0);
        let mut state = SurfaceState::new(layout);
        state.commit(1);
        assert!(!state.is_geometry_synced());

        // Blank and partially-painted gutter frames are rejected.
        let blank = vec![0u8; 10 * 8 * 4];
        let rev1 = FrameMeta {
            document: 1,
            layout_revision: 1,
            scale: 1.0,
            scale_mode: ScaleMode::Exact,
            width: 10,
            height: 8,
        };
        assert!(!state.accept_paint(1, rev1, &blank));
        assert!(!state.is_geometry_synced());

        let mut partial = opaque_frame(10, 8);
        partial[(9) * 4 + 3] = 0; // transparent top-right corner gutter
        assert!(!state.accept_paint(1, rev1, &partial));
        assert!(!state.is_geometry_synced());

        // Valid rev-1 frame syncs geometry and enables clicks.
        let px1 = opaque_frame(10, 8);
        assert!(state.accept_paint(1, rev1, &px1));
        assert!(state.is_geometry_synced());
        assert!(state.can_display_retained());

        // Scale change to 2x bumps revision to 2, retains rev-1 frame for
        // clipped display, and inhibits clicks until rev-2 pixels arrive.
        let r2 = state
            .measure(PageBounds::new(0.0, 42.0, 10.0, 8.0), 2.0)
            .unwrap();
        assert_eq!(r2.revision, 2);
        assert!(state.can_display_retained());
        assert!(!state.is_geometry_synced());

        // Retired rev-1 paint is rejected.
        assert!(!state.accept_paint(1, rev1, &px1));
        assert!(!state.is_geometry_synced());

        // Rev-2 exact paint restores synced state.
        let rev2 = FrameMeta {
            document: 1,
            layout_revision: 2,
            scale: 2.0,
            scale_mode: ScaleMode::Exact,
            width: 20,
            height: 16,
        };
        let px2 = opaque_frame(20, 16);
        assert!(state.accept_paint(1, rev2, &px2));
        assert!(state.is_geometry_synced());

        // Navigation commit clears the image immediately (never retains old document).
        state.commit(2);
        assert!(!state.can_display_retained());
        assert!(!state.is_geometry_synced());
        // Old document's frame is rejected under new document.
        assert!(!state.accept_paint(1, rev2, &px2));

        // Renderer error clears immediately as well.
        let doc2 = FrameMeta {
            document: 2,
            ..rev2
        };
        assert!(state.accept_paint(2, doc2, &px2));
        assert!(state.is_geometry_synced());
        state.fail("Page renderer exited (9)".into());
        assert!(!state.can_display_retained());
        assert!(!state.is_geometry_synced());
    }
}

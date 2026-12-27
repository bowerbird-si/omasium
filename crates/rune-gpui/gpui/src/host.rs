//! The Rune side: one windowless Rune app whose state holds the GPUI-shaped [`App`], and one
//! shared window for each of its windows.
use std::any::TypeId;
use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::AcqRel};
use std::time::{Duration, Instant};

use rune::{AppHandle, Cx, Drag, El, Ime, KeyEvent, Phase, PointerButton, Tx, el};

use crate::app::Op;
use crate::elements::{self, DragSource, Lower, ScrollHandle, key_name};
use crate::field::Field;
use crate::window::{Early, Frame, Node, WindowSignal};
use crate::*;

/// How long the first window waits to hear which GPU draws it.
const GPU_WAIT: Duration = Duration::from_millis(600);
/// How long quitting waits for what the app still has to save.
const QUIT_GRACE: Duration = Duration::from_secs(3);

/// Rune's app state.
pub struct Host {
    app: Rc<RefCell<App>>,
    handle: AppHandle<Host>,
    /// What is typed in each text field. Rune edits it in place.
    pub(crate) fields: RefCell<HashMap<EntityId, Field>>,
    start: Option<Box<dyn FnOnce(&mut App)>>,
    started: Instant,
}

/// Runs the app until it quits. `start` opens its windows.
pub fn run(assets: Rc<dyn AssetSource>, start: impl FnOnce(&mut App) + 'static) {
    let handle: Rc<RefCell<Option<AppHandle<Host>>>> = Rc::default();
    let slot = handle.clone();
    let mut spec = rune::AppSpec::new(
        "Omasium",
        (1280.0, 820.0),
        || unreachable!("the app is made by its closure"),
        |_: &Host, _: &mut Cx<Host>| el(),
    );
    spec.setup = Some(Host::setup);
    let app = rune::App::new_with(spec, move || Host {
        app: App::new_cell(assets),
        handle: slot.take().expect("set before the app runs"),
        fields: RefCell::default(),
        start: Some(Box::new(start)),
        started: Instant::now(),
    });
    *handle.borrow_mut() = Some(app.handle());
    // Rune would keep compiled shaders in `~/.cache/rune`; GPU drivers have a cache of their own.
    rune::set_pipeline_cache(false);
    // Rune would end the process here and now. What the app holds has work left to do when it is
    // dropped, such as noting that the session ended well.
    rune::orderly_exit();
    app.windowless()
        .modifier_keys()
        // Rune has flags for development, and these are the browser's.
        .args([])
        .on_clipboard_change(read_clipboard)
        .on_display_close(crate::hold::forget)
        .run();
}
/// Runs the app with no display until it quits. Its windows have views and are never drawn.
pub fn run_headless(assets: Rc<dyn AssetSource>, start: impl FnOnce(&mut App) + 'static) {
    let app = App::new_cell(assets);
    let foreground = app.borrow().foreground().clone();
    app.borrow_mut().update(start);
    loop {
        let ops = std::mem::take(&mut *app.borrow().ops.borrow_mut());
        for op in ops {
            match op {
                Op::Open(id, _) => app.borrow_mut().build(id),
                Op::Quit => return,
                _ => {}
            }
        }
        if !foreground.run_ready() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
fn window_name(id: WindowId) -> String {
    format!("w{}", id.as_u64())
}
fn window_id(name: Option<&str>) -> Option<WindowId> {
    Some(WindowId::from(
        name?.strip_prefix('w')?.parse::<u64>().ok()?,
    ))
}

impl Host {
    fn setup(&mut self, _: rune::Waker) {
        let handle = self.handle.clone();
        let queued = Arc::new(AtomicBool::new(false));
        let foreground = self.app.borrow().foreground().clone();
        foreground.set_waker(Arc::new(move || {
            if !queued.swap(true, AcqRel) {
                let queued = queued.clone();
                handle.update_if(move |host, tx| {
                    queued.store(false, std::sync::atomic::Ordering::Release);
                    host.pump(tx)
                });
            }
        }));
        if let Some(start) = self.start.take() {
            self.app.borrow_mut().update(start);
        }
        foreground.wake();
    }

    /// Runs tasks that are ready and what they asked for. Whether a window has to draw.
    fn pump(&mut self, tx: &mut Tx) -> bool {
        for surface in crate::hold::rested() {
            let resting = self.app.borrow().window_on(surface);
            if let Some(id) = resting {
                let _ = self.app.borrow_mut().with_window(id, Window::rest);
            }
        }
        // Until its first window has a view, the app would find it has none.
        if !self.app.borrow().is_opening() {
            let playing = self.app.borrow().playing();
            for id in playing {
                let _ = self.app.borrow_mut().with_window(id, Window::play_fingers);
            }
            let foreground = self.app.borrow().foreground().clone();
            foreground.run_ready();
        }
        self.settle(None, tx)
    }

    /// Runs `f` for something that happened in window `id`, and then what it led to.
    pub(crate) fn event<R>(
        &mut self,
        id: WindowId,
        tx: &mut Tx,
        f: impl FnOnce(&mut Window, &mut App) -> R,
    ) -> Option<R> {
        let mods = Modifiers::from_rune(tx.mods());
        let result = self.app.borrow_mut().with_window(id, |window, cx| {
            window.modifiers = mods;
            let result = f(window, cx);
            window.signal_focus(cx);
            result
        });
        if !self.settle(Some(id), tx) {
            tx.live_only();
        }
        result.ok()
    }

    /// Does what only Rune can, now that a `Tx` is at hand. Whether a window has to draw.
    fn settle(&mut self, here: Option<WindowId>, tx: &mut Tx) -> bool {
        loop {
            let ops = std::mem::take(&mut *self.app.borrow().ops.borrow_mut());
            if ops.is_empty() {
                break;
            }
            for op in ops {
                self.run_op(op, tx);
            }
        }
        let mut app = self.app.borrow_mut();
        let stale: Vec<WindowId> = app
            .windows
            .iter()
            .filter(|(_, w)| {
                w.as_ref()
                    .is_some_and(|w| !w.dirty && !w.canvas_dirty.is_empty())
            })
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            let _ = app.with_window(id, repaint_canvases);
        }
        if let Some(here) = here {
            ScrollHandle::apply_moves(here, tx);
        }
        app.windows.values().flatten().any(|w| w.dirty)
    }

    fn run_op(&mut self, op: Op, tx: &mut Tx) {
        match op {
            Op::Open(id, options) => self.open(id, *options),
            Op::Copy(text) => tx.copy(text),
            Op::CopyImage(image) => {
                tx.copy_formats(
                    rune::ClipboardOffer::new().mime(image.format.mime_type(), image.bytes.clone()),
                );
            }
            Op::OpenPaths(options, answer) => {
                let ask = rune::FileDialogOptions {
                    title: options
                        .prompt
                        .as_ref()
                        .map(|p| p.to_string())
                        .unwrap_or_default(),
                    ..Default::default()
                };
                let many = move |_: &mut Host, paths: rune::FileDialogFilesResult, _: &mut Tx| {
                    let _ = answer.send(paths.map_err(|e| anyhow::anyhow!("{e:?}")));
                };
                match (options.directories, options.multiple) {
                    (true, true) => tx.open_folders(ask, many),
                    (false, true) => tx.open_files(ask, many),
                    (folder, false) => {
                        let one =
                            move |host: &mut Host, path: rune::FileDialogResult, tx: &mut Tx| {
                                many(host, path.map(|p| p.map(|p| vec![p])), tx);
                            };
                        if folder {
                            tx.open_folder(ask, one);
                        } else {
                            tx.open_file(ask, one);
                        }
                    }
                }
            }
            Op::SavePath(directory, name, answer) => {
                let ask = rune::FileDialogOptions {
                    directory: Some(directory),
                    file_name: name,
                    ..Default::default()
                };
                tx.save_file(
                    ask,
                    move |_: &mut Host, path: rune::FileDialogResult, _: &mut Tx| {
                        let _ = answer
                            .send(path.map_err(|e| anyhow::anyhow!("{e:?}"))
                                as Result<Option<PathBuf>>);
                    },
                );
            }
            Op::OpenUrl(url) => {
                let _ = tx.open_url_redacted(&url);
            }
            Op::Quit => {
                self.finish();
                self.handle.quit();
            }
        }
    }

    /// Gives the quit handlers their chance to save.
    fn finish(&mut self) {
        let pending = self.app.borrow_mut().begin_quit();
        let foreground = self.app.borrow().foreground().clone();
        let mut all = Box::pin(futures::future::join_all(pending));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let deadline = Instant::now() + QUIT_GRACE;
        while all.as_mut().poll(&mut cx).is_pending() && Instant::now() < deadline {
            if !foreground.run_ready() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn open(&mut self, id: WindowId, options: WindowOptions) {
        let (title, size) = {
            let app = self.app.borrow();
            let Some(window) = app.windows.get(&id).and_then(|w| w.as_ref()) else {
                return; // Closed before it opened.
            };
            (window.title.clone().unwrap_or_default(), window.size)
        };
        let mut spec = rune::SharedWindowSpec::new(
            window_name(id),
            title,
            (size.width.0, size.height.0),
            view,
        )
        .poll(Host::poll)
        .on_key_capture(|h, event, tx| h.key(event, true, tx))
        .on_key_up_capture(|h, event, tx| h.key(event, false, tx))
        .on_mods(|h, mods, tx| {
            let Some(id) = window_id(tx.window_key()) else {
                return;
            };
            h.event(id, tx, |w, cx| {
                w.modifiers_changed(Modifiers::from_rune(mods), cx)
            });
        })
        .on_focus(Host::focused)
        .on_visibility(|h, visible, tx| {
            let Some(id) = window_id(tx.window_key()) else {
                return;
            };
            h.event(id, tx, |window, cx| {
                window.visible = visible;
                window.signal(WindowSignal::Visibility, cx);
            });
        })
        .on_ime(Host::ime)
        .on_close(|h, tx| {
            let Some(id) = window_id(tx.window_key()) else {
                return;
            };
            h.event(id, tx, |window, _| window.remove_window());
        });
        let class = options.app_id.as_deref().map(str::to_owned);
        if let Some(class) = &class {
            // What the compositor hears first. The first window's is every later one's as well,
            // until `tell_class`.
            rune::set_app_id(class.clone());
        }
        if let Some(min) = options.window_min_size {
            spec = spec.min_size((min.width.0, min.height.0));
        }
        let native = self.handle.open_shared_window(spec);
        let _ = self.app.borrow_mut().with_window(id, |window, _| {
            window.native = Some(native);
            window.class = class;
        });
    }

    /// Before every frame of a window: the requests that need its own `Tx`.
    fn poll(&mut self, _: f64, tx: &mut Tx) -> bool {
        let Some(id) = window_id(tx.window_key()) else {
            return false;
        };
        let app = self.app.clone();
        let _ = app
            .borrow_mut()
            .with_window(id, |window, _| window.tell_class());
        if app.borrow().is_unbuilt(id) {
            tx.wake_after(Duration::from_millis(4));
            return true;
        }
        let _ = app.borrow_mut().with_window(id, |window, cx| {
            let native = window.native.as_ref();
            let display = native
                .and_then(|n| n.display())
                .and_then(|d| d.name.clone());
            // `Display` has no rate, but the window under Rune's handle does.
            let refresh = native
                .and_then(|n| n.native_window())
                .and_then(|w| w.current_monitor()?.refresh_rate_millihertz())
                .filter(|rate| *rate > 0)
                .map(|rate| Duration::from_secs_f64(1000.0 / f64::from(rate)));
            if (&display, refresh) != (&window.display, window.refresh) {
                (window.display, window.refresh) = (display, refresh);
                window.signal(WindowSignal::Display, cx);
            }
            if window.title != window.told_title {
                window.told_title.clone_from(&window.title);
                tx.set_title(window.title.clone().unwrap_or_default());
            }
            if let Some(on) = window.set_fullscreen.take() {
                tx.set_full_screen(on);
            }
            if window.focus != window.rune_focus {
                window.rune_focus.clone_from(&window.focus);
                match &window.focus {
                    Some(focus) if focus.text => tx.focus_when_shown(focus.key(), false),
                    _ => tx.blur(),
                }
            }
        });
        self.settle(Some(id), tx)
    }

    fn drag_blinked(&self) -> bool {
        let app = self.app.borrow();
        let active = |id| matches!(app.windows.get(&id), Some(Some(w)) if w.active);
        app.drag_blinked(active)
    }
    /// Where a drag was let go that Rune says was cancelled, if it was.
    fn dropped_on(&self) -> Option<(WindowId, usize)> {
        let target = self.app.borrow().drag_target;
        target.filter(|_| self.drag_blinked())
    }

    fn focused(&mut self, focused: bool, tx: &mut Tx) {
        let Some(id) = window_id(tx.window_key()) else {
            return;
        };
        if focused {
            read_clipboard(self, tx);
        }
        self.event(id, tx, |window, cx| {
            window.active = focused;
            cx.drag_focus(id, focused);
            window.signal(WindowSignal::Activation, cx);
        });
    }

    fn key(&mut self, event: &KeyEvent, down: bool, tx: &mut Tx) -> bool {
        let Some(id) = window_id(tx.window_key()) else {
            return false;
        };
        let is_down = match &event.key {
            rune::Key::Modifier { pressed, .. } => {
                // Rune delivers standalone modifier transitions through `on_key` with `pressed`.
                if !down {
                    return false;
                }
                *pressed
            }
            _ => down,
        };
        let Some(keystroke) = Keystroke::from_rune(&event.key, event.mods, tx.key_base())
            .map(|k| k.with_physical(tx.physical_key()))
        else {
            return false;
        };
        let is_held = tx.key_repeat();
        let rune_event = event;
        self.event(id, tx, |window, cx| {
            if is_down {
                let event = KeyDownEvent {
                    keystroke,
                    is_held,
                    prefer_character_input: false,
                };
                window.hold_early(Early::Key(rune_event.clone(), event.clone()))
                    || window.key_down(&event, cx)
            } else {
                window.key_up(&KeyUpEvent { keystroke }, cx);
                false
            }
        })
        .unwrap_or(false)
    }

    /// Composition for whatever draws its own text; Rune's fields handle their own.
    fn ime(&mut self, ime: &Ime, tx: &mut Tx) -> bool {
        let Some(id) = window_id(tx.window_key()) else {
            return false;
        };
        self.event(id, tx, |window, cx| {
            if let Ime::Commit(text) = ime
                && window.hold_early(Early::Text(text.to_string()))
            {
                return true;
            }
            if window.text_field() {
                return false;
            }
            let Some(handler) = window.input_handler() else {
                return false;
            };
            match ime {
                Ime::Preedit(text, cursor, _) => {
                    let utf16 = |at: usize| text.get(..at).map_or(0, |t| t.encode_utf16().count());
                    let selected = cursor.map(|(a, b)| utf16(a)..utf16(b));
                    handler.mark(text, selected, window, cx);
                }
                Ime::Commit(text) => handler.commit(text, window, cx),
                Ime::Disabled => handler.unmark(window, cx),
                Ime::Select(_) | Ime::Enabled => return false,
            }
            true
        })
        .unwrap_or(false)
    }
}

/// Keeps what is on the clipboard at hand: the shell reads it without waiting, Rune answers later.
fn read_clipboard(_: &mut Host, tx: &mut Tx) {
    tx.read_clipboard(
        |host: &mut Host, content: &rune::ClipboardContent, tx: &mut Tx| {
            host.app.borrow_mut().clipboard = clipboard_item(content);
            tx.live_only();
        },
    );
    tx.live_only();
}
fn clipboard_item(content: &rune::ClipboardContent) -> Option<ClipboardItem> {
    if let Some(image) = content.image() {
        let image = Image::from_bytes(ImageFormat::Png, image.png().to_vec());
        return Some(ClipboardItem::new_image(&image));
    }
    let text = content.text();
    (!text.is_empty()).then(|| ClipboardItem::new_string(text.to_owned()))
}

/// Runs the closures of canvases whose view changed. New pixels go straight to what is already
/// on screen; anything else makes the window draw.
fn repaint_canvases(window: &mut Window, cx: &mut App) {
    for id in std::mem::take(&mut window.canvas_dirty) {
        let Some((view, key)) = window.canvas_views.get(&id).cloned() else {
            continue;
        };
        let read = cx.accessed.take();
        let changed = match view.render(window, cx).into_canvas() {
            Some(canvas) => canvas.run(key, window, cx),
            None => true,
        };
        *cx.accessed.borrow_mut() = read;
        window.dirty |= changed;
    }
}

fn view(host: &Host, cx: &mut Cx<Host>) -> El {
    let Some(id) = window_id(cx.window_key()) else {
        return el();
    };
    let mut app = host.app.borrow_mut();
    let _ = app.with_window(id, |window, _| window.tell_class());
    let (width, height) = cx.window_size();
    if let Some(gpu) = cx.gpu_adapter_info() {
        crate::surfaces::set_adapter(GpuSpecs {
            is_software_emulated: gpu.device_type == rune::DeviceType::Cpu,
            device_name: gpu.name.clone(),
            driver_name: gpu.driver.clone(),
            driver_info: gpu.driver_info.clone(),
        });
    }
    if app.is_unbuilt(id) {
        // The first window's GPU comes up beside its first frames. `poll` keeps them coming.
        if !gpu_known(host.started) {
            return el();
        }
        app.build(id);
        app.foreground().wake();
    }
    let drawn = app.with_window(id, |window, app| {
        let now = size(px(width), px(height));
        let scale = cx.env().scale;
        window.fullscreen = cx.is_full_screen();
        window.a11y = cx.a11y_active();
        if window.size != now || window.scale != scale {
            (window.size, window.scale) = (now, scale);
            window.signal(WindowSignal::Bounds, app);
        }
        for f in std::mem::take(&mut window.next_frame) {
            f(window, app);
        }
        window.signal_focus(app);
        draw(host, window, app)
    });
    if app.windows.values().flatten().any(|w| w.dirty) {
        // Drawing itself changed something, so there is another frame to draw.
        app.foreground().wake();
    }
    drawn.unwrap_or_else(|_| el())
}

/// Whether what the GPU can do is known, or it is taking so long that there may be none. Rune
/// doesn't tell an app that a window stays on the CPU, so without a usable GPU this waits it out.
fn gpu_known(started: Instant) -> bool {
    crate::surfaces::adapter().is_some() || started.elapsed() > GPU_WAIT
}

fn draw(host: &Host, window: &mut Window, app: &mut App) -> El {
    let id = window.id();
    window.dirty = false;
    window.canvas_dirty.clear();
    window.canvas_views.clear();
    window.input = None;
    window.next_nodes = Rc::new(Frame::default());
    crate::a11y::forget(id);
    for canvas in window.canvases.values_mut() {
        canvas.live = false;
    }
    app.accessed.borrow_mut().clear();
    host.fields.borrow_mut().retain(|id, _| app.is_alive(*id));

    let Some(root) = window.root.clone() else {
        return el();
    };
    let mut cx = Lower::new(window, app, host);
    cx.push_node(Node::root());
    let content = root.into_any_element();
    let mut e = el()
        .w_full()
        .h_full()
        .items_stretch()
        // GPUI has no motion of its own; see [`crate::look`] for what does move.
        .instant_changes()
        .child(cx.child(0, content).grow(1.0).min_w(0.0));
    if let Some(prompt) = cx.window.prompt.as_ref().map(|p| p.0.clone()) {
        let node = cx.push_node(Node::blocker());
        cx.node = node;
        let prompt = cx.child(1, prompt.into_any_element());
        cx.node = 0;
        let over = rune::col()
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .hit()
            .a11y_modal()
            .child(prompt.grow(1.0));
        e = e.child(pointer(over, id, node));
    }
    let tooltip = cx
        .window
        .tooltip
        .as_ref()
        .and_then(|t| Some((t.anchor.clone(), t.view.clone()?)));
    if let Some((anchor, tooltip)) = tooltip {
        let tooltip = cx.child(2, tooltip.into_any_element());
        e = e.child(
            el().anchored(anchor, rune::Side::Bottom, rune::Align::Center, 6.0)
                .child(tooltip)
                .key("tooltip")
                .animated_changes()
                .transition(rune::Transition::opacity()),
        );
    }
    if let Some(caret) = window.input_handler().and_then(|h| h.caret(window, app)) {
        e = e.child(
            el().absolute(caret.origin.x.0, caret.origin.y.0)
                .size(1.0, caret.size.height.0.max(1.0))
                .ime_cursor(),
        );
    }

    window.frame = std::mem::take(&mut window.next_nodes);
    window.canvases.retain(|_, c| c.live);
    window.tracked = app.accessed.borrow().clone();
    // The root hears what nothing else did, and every move.
    e = magnify(wheel(pointer(e, id, 0), id, 0), id, 0);
    // Rune asks what is around an element, never the element itself, about a screen reader's action.
    e.on_a11y_action(move |h: &mut Host, key, action, tx| {
        h.event(id, tx, |window, cx| {
            crate::a11y::act(window, key, action, cx)
        })
        .unwrap_or(false)
    })
    .on_pointer_move_local(move |h: &mut Host, p, tx| {
        h.event(id, tx, |window, cx| {
            window.moved(point(px(p.window_x), px(p.window_y)), cx);
        });
    })
    .on_hover_change(move |h: &mut Host, inside, tx| {
        if !inside {
            h.event(id, tx, |window, cx| window.mouse_exit(cx));
        }
    })
}

// --- Pointer ---

const OTHER_BUTTONS: [PointerButton; 4] = [
    PointerButton::Secondary,
    PointerButton::Middle,
    PointerButton::Back,
    PointerButton::Forward,
];

fn down_event(
    window: &Window,
    button: MouseButton,
    position: Point<Pixels>,
    clicks: u32,
) -> MouseDownEvent {
    MouseDownEvent {
        button,
        position,
        modifiers: window.modifiers,
        click_count: clicks.max(1) as usize,
        first_mouse: false,
    }
}
fn up_event(down: &MouseDownEvent, window: &Window, position: Point<Pixels>) -> MouseUpEvent {
    MouseUpEvent {
        button: down.button,
        position,
        modifiers: window.modifiers,
        click_count: down.click_count,
    }
}

/// Presses on `e`, with every button, go to `node`.
pub(crate) fn pointer(e: El, window: WindowId, node: usize) -> El {
    e.pointer_buttons(OTHER_BUTTONS)
        .on_drag(move |h: &mut Host, drag: &mut Drag, tx| {
            let Some(button) = MouseButton::from_rune(tx.button()) else {
                return;
            };
            let at = point(px(drag.window[0]), px(drag.window[1]));
            let inside = (0.0..=drag.w).contains(&drag.x) && (0.0..=drag.h).contains(&drag.y);
            let (phase, clicks, cancelled) = (drag.phase, drag.clicks, drag.cancelled);
            let deliver = move |h: &mut Host, tx: &mut Tx, node: usize| {
                h.event(window, tx, |window, cx| match phase {
                    Phase::Down => {
                        let down = down_event(window, button, at, clicks);
                        window.down = Some(down.clone());
                        window.mouse_down(node, &down, cx);
                    }
                    Phase::Move => window.moved(at, cx),
                    Phase::Up => {
                        if let Some(down) = window.down.take() {
                            let up = up_event(&down, window, at);
                            window.mouse_up(node, &down, &up, inside && !cancelled, cx);
                        }
                    }
                });
            };
            if phase == Phase::Move || button == MouseButton::Left {
                return deliver(h, tx, node);
            }
            // The other buttons come here before a drag source inside gets to hear of them.
            tx.element_at(
                drag.window[0],
                drag.window[1],
                move |h: &mut Host, over, tx| {
                    let inner = over.and_then(|p| p.data::<Draggable>().map(|d| d.0));
                    deliver(h, tx, inner.map_or(node, |inner| inner.max(node)));
                },
            );
            tx.live_only();
        })
}

/// The node of a drag source, for whoever gets its presses.
struct Draggable(usize);

/// An element that can be dragged. Rune gives those no `on_drag`, only whole presses.
pub(crate) fn drag_source(e: El, window: WindowId, node: usize, source: DragSource) -> El {
    let press = move |h: &mut Host, button: MouseButton, tx: &mut Tx| {
        let clicks = tx.press_clicks();
        h.event(window, tx, |window, cx| {
            let at = window.pointer;
            let down = down_event(window, button, at, clicks);
            window.mouse_down(node, &down, cx);
            let up = up_event(&down, window, at);
            window.mouse_up(node, &down, &up, true, cx);
        });
    };
    let files = source.files.clone();
    let mut e = e
        .data(Draggable(node))
        .on_press(move |h: &mut Host, tx: &mut Tx| press(h, MouseButton::Left, tx))
        .on_middle_press(move |h: &mut Host, tx: &mut Tx| press(h, MouseButton::Middle, tx))
        .on_secondary_press_local(move |h: &mut Host, _, tx: &mut Tx| {
            press(h, MouseButton::Right, tx)
        })
        .on_drag_payload(|_: &Host| Some(elements::payload()))
        .on_payload_drag_start(move |h: &mut Host, _, tx| {
            h.event(window, tx, |window, cx| {
                window.tooltip = None;
                let view = (source.view)(window, cx);
                cx.drag = Some(elements::Drag {
                    value: source.value.clone(),
                    view,
                });
                (cx.drag_target, cx.drag_unfocused) = (None, None);
                window.dirty = true;
            });
        })
        .on_payload_drag_end(move |h: &mut Host, outcome, tx| {
            if outcome == rune::PayloadDragOutcome::Cancelled
                && let Some((id, node)) = h.dropped_on()
            {
                h.event(id, tx, |window, cx| window.drop_on(node, cx));
            }
            h.event(window, tx, |window, cx| {
                cx.drag = None;
                window.drag_over = None;
                window.dirty = true;
            });
        })
        .drag_preview(move |h: &Host| {
            let Ok(mut app) = h.app.try_borrow_mut() else {
                return el();
            };
            let Some(view) = app.drag.as_ref().map(|d| d.view.clone()) else {
                return el();
            };
            app.with_window(window, |window, app| {
                let mut cx = Lower::new(window, app, h);
                cx.child(3, view.into_any_element())
            })
            .unwrap_or_else(|_| el())
        });
    if let Some(files) = files {
        e = e.drag_out(move |h: &Host| {
            let payload = h
                .app
                .borrow_mut()
                .with_window(window, |window, cx| files(window, cx))
                .ok()
                .flatten()?;
            let ExternalDragPayload::Files(paths) = payload;
            let mut item = rune::DragItem::new();
            for (path, _) in paths.entries() {
                item = item.file(path);
            }
            Some(item)
        });
    }
    e
}

/// Marks what is dragged over `e`, and drops it there, if it is one of `kinds`.
pub(crate) fn drop_target(
    e: El,
    window: WindowId,
    node: usize,
    key: u64,
    kinds: Rc<[TypeId]>,
) -> El {
    let takes = move |cx: &App| {
        cx.drag
            .as_ref()
            .is_some_and(|d| kinds.contains(&(*d.value).type_id()))
    };
    e.on_payload_hover(move |h: &mut Host, hover: &rune::PayloadHover, tx| {
        let over = hover.over();
        let blinked = h.drag_blinked();
        h.event(window, tx, |window, cx| {
            if over && takes(cx) {
                cx.drag_target = Some((window.id(), node));
            } else if cx.drag_target == Some((window.id(), node)) && !blinked {
                cx.drag_target = None;
            }
            let now = if over && takes(cx) {
                Some(key)
            } else if window.drag_over == Some(key) {
                None
            } else {
                window.drag_over
            };
            if now != window.drag_over {
                window.drag_over = now;
                window.dirty = true;
            }
        });
    })
    .on_payload_drop(move |h: &mut Host, _, _, tx| {
        h.event(window, tx, |window, cx| window.drop_on(node, cx));
    })
}

fn phase(phase: rune::GesturePhase, cancelled: bool) -> TouchPhase {
    match phase {
        rune::GesturePhase::Began => TouchPhase::Started,
        rune::GesturePhase::Ended if cancelled => TouchPhase::Cancelled,
        rune::GesturePhase::Ended => TouchPhase::Ended,
        _ => TouchPhase::Moved,
    }
}
/// Rune moves 12 points for what a touchpad calls one, and GPUI 3.
const FINGER_GAIN: f32 = 3.0 / 12.0;
/// What GPUI makes of a notch on Linux.
const LINES_PER_NOTCH: f32 = 3.0;
/// The next notch after this long is not of the same turn of the wheel.
const NOTCH_GAP: Duration = Duration::from_secs(1);

pub(crate) fn wheel(e: El, window: WindowId, node: usize) -> El {
    e.on_wheel(move |h: &mut Host, wheel, tx| {
        let clock = tx.clock();
        let delta = if wheel.precise {
            let gain = if wheel.touch { 1.0 } else { FINGER_GAIN };
            ScrollDelta::Pixels(point(px(wheel.dx * gain), px(wheel.dy * gain)))
        } else {
            let lines = |ticks: Option<f32>, points: f32| {
                ticks.unwrap_or(if points == 0.0 { 0.0 } else { points.signum() }) * LINES_PER_NOTCH
            };
            ScrollDelta::Lines(point(
                lines(wheel.ticks_x, wheel.dx),
                lines(wheel.ticks, wheel.dy),
            ))
        };
        h.event(window, tx, |window, cx| {
            // `wheel` counts from the element's corner, which only for the root is the window's.
            // So the first time, whoever is under the pointer leaves it to the root to answer.
            if node != 0 {
                if !window.pointer_known {
                    window
                        .wheel_to
                        .get_or_insert_with(|| (window.frame.clone(), node, Instant::now()));
                    return false;
                }
                window.wheel_to = None;
            } else if !window.pointer_known {
                window.point_at(point(px(wheel.x), px(wheel.y)));
            } else if wheel.precise && wheel.phase == rune::GesturePhase::Began {
                window.wheel_to = None;
            }
            // Rune keeps sending a gesture where it was first taken, and quick notches are one.
            let now = Instant::now();
            window.wheel_to.take_if(|(_, _, at)| now - *at > NOTCH_GAP);
            let (frame, node) = match &mut window.wheel_to {
                Some((frame, node, at)) => {
                    *at = now;
                    (frame.clone(), *node)
                }
                None => (window.frame.clone(), node),
            };
            if wheel.precise {
                window.scrolling = Some((frame.clone(), node));
                if let Some(native) = &window.native {
                    crate::hold::listen(native);
                }
            }
            window.modifiers = Modifiers::from_rune(wheel.mods);
            if let ScrollDelta::Pixels(delta) = delta
                && !wheel.touch
                && !wheel.cancelled
            {
                let heard = window.hears_scroll(&frame, node);
                if heard {
                    let ago = wheel
                        .time
                        .map_or(0.0, |time| (clock - time).clamp(0.0, 0.1));
                    let time = now - Duration::from_secs_f64(ago);
                    let lifted = wheel.phase == rune::GesturePhase::Ended;
                    window.fingers_moved((frame, node), delta, time, lifted, cx);
                }
                return heard;
            }
            let event = ScrollEvent {
                position: window.pointer(),
                delta,
                modifiers: window.modifiers,
                touch_phase: phase(wheel.phase, wheel.cancelled),
                source: if wheel.touch {
                    ScrollSource::Touch
                } else {
                    ScrollSource::Pointer
                },
            };
            window.scroll_in(frame, node, &event, cx)
        })
        .unwrap_or(false)
    })
}
pub(crate) fn magnify(e: El, window: WindowId, node: usize) -> El {
    e.on_magnify(move |h: &mut Host, pinch, tx| {
        // Ctrl and the wheel is a pinch to Rune; the shell zooms with it as a scroll.
        if pinch.wheel {
            return false;
        }
        h.event(window, tx, |window, cx| {
            // As in `wheel`, except that the rest of the pinch will do.
            if !window.pointer_known {
                if node == 0 {
                    window.point_at(point(px(pinch.x), px(pinch.y)));
                }
                return false;
            }
            let event = PinchEvent {
                position: window.pointer(),
                delta: pinch.delta,
                modifiers: window.modifiers,
                phase: phase(pinch.phase, pinch.cancelled),
            };
            window.pinch(node, &event, cx);
            true
        })
        .unwrap_or(false)
    })
}

/// The Rune key of element `key`, for views drawn natively.
pub fn rune_key(key: u64) -> String {
    key_name(key)
}

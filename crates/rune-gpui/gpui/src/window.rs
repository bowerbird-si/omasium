//! One window: focus, the last drawn frame's listeners, and dispatch over them.
//!
//! Rune owns layout, hit testing and drawing. Its handlers name the innermost node an event
//! reached; bubbling from there follows GPUI's rules, over a tree of nodes recorded while drawing.
use std::any::{Any, TypeId};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use futures::channel::oneshot;

use crate::app::Subscribers;
use crate::elements::{AnyElement, CanvasState, ElementKey};
use crate::events::ActionListener;
use crate::platform::InputHandler;
use crate::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WindowId(pub(crate) u64);
impl WindowId {
    pub fn as_u64(self) -> u64 {
        self.0
    }
}
impl From<u64> for WindowId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AnyWindowHandle(WindowId);
impl AnyWindowHandle {
    pub(crate) fn new(id: WindowId) -> Self {
        Self(id)
    }
    pub fn window_id(&self) -> WindowId {
        self.0
    }
    /// The typed handle, if the window's root is a `V`.
    pub fn downcast<V: 'static>(&self) -> Option<WindowHandle<V>> {
        ROOT_TYPES
            .with_borrow(|roots| roots.get(&self.0) == Some(&TypeId::of::<V>()))
            .then(|| WindowHandle::new(self.0))
    }
    pub fn update<C: AppContext, R>(
        self,
        cx: &mut C,
        f: impl FnOnce(AnyView, &mut Window, &mut App) -> R,
    ) -> Result<R> {
        cx.update_window(self, f)
    }
}
thread_local! {
    static ROOT_TYPES: RefCell<HashMap<WindowId, TypeId>> = RefCell::default();
}
/// Window `id` has closed.
pub(crate) fn forget(id: WindowId) {
    ROOT_TYPES.with_borrow_mut(|roots| roots.remove(&id));
}

pub struct WindowHandle<V>(AnyWindowHandle, PhantomData<fn(V) -> V>);
impl<V> Clone for WindowHandle<V> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<V> Copy for WindowHandle<V> {}
impl<V> PartialEq for WindowHandle<V> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl<V> std::fmt::Debug for WindowHandle<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl<V> std::ops::Deref for WindowHandle<V> {
    type Target = AnyWindowHandle;
    fn deref(&self) -> &AnyWindowHandle {
        &self.0
    }
}
impl<V> From<WindowHandle<V>> for AnyWindowHandle {
    fn from(handle: WindowHandle<V>) -> Self {
        handle.0
    }
}
impl<V: 'static> WindowHandle<V> {
    pub(crate) fn new(id: WindowId) -> Self {
        ROOT_TYPES.with_borrow_mut(|roots| roots.insert(id, TypeId::of::<V>()));
        Self(AnyWindowHandle(id), PhantomData)
    }
    pub fn window_id(&self) -> WindowId {
        self.0.0
    }
    pub fn update<C: AppContext, R>(
        &self,
        cx: &mut C,
        f: impl FnOnce(&mut V, &mut Window, &mut Context<V>) -> R,
    ) -> Result<R> {
        cx.update_window(self.0, |root, window, cx| {
            let root = root
                .downcast::<V>()
                .map_err(|_| anyhow::anyhow!("window has another root"))?;
            Ok(root.update(cx, |root, cx| f(root, window, cx)))
        })?
    }
    pub fn entity<C: AppContext>(&self, cx: &mut C) -> Result<Entity<V>> {
        cx.update_window(self.0, |root, _, _| {
            root.downcast::<V>()
                .map_err(|_| anyhow::anyhow!("window has another root"))
        })?
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct FocusId(u64);
/// How long a field can take to get on screen.
const FIELD_SHOWS: Duration = Duration::from_secs(2);
/// Something typed before the field it is for was on screen.
pub(crate) enum Early {
    Key(rune::KeyEvent, KeyDownEvent),
    Text(String),
}
#[derive(Clone, Debug)]
pub struct FocusHandle {
    id: FocusId,
    pub(crate) tab_stop: Option<bool>,
    pub(crate) tab_index: isize,
    /// It belongs to one of Rune's own text fields, so Rune has to focus it too.
    pub(crate) text: bool,
}
impl PartialEq for FocusHandle {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}
impl Eq for FocusHandle {}
impl FocusHandle {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: FocusId(NEXT.fetch_add(1, Relaxed)),
            tab_stop: None,
            tab_index: 0,
            text: false,
        }
    }
    /// The handle of a [`TextField`].
    pub fn for_text(mut self) -> Self {
        self.text = true;
        self
    }
    pub(crate) fn id(&self) -> FocusId {
        self.id
    }
    /// What the element that tracks this handle is keyed by, for Rune to focus.
    pub(crate) fn key(&self) -> String {
        format!("focus-{}", self.id.0)
    }
    pub fn tab_stop(mut self, on: bool) -> Self {
        self.tab_stop = Some(on);
        self
    }
    pub fn tab_index(mut self, index: isize) -> Self {
        self.tab_index = index;
        self
    }
    pub fn focus(&self, window: &mut Window, _cx: &mut App) {
        window.set_focus(Some(self.clone()));
    }
    pub fn is_focused(&self, window: &Window) -> bool {
        window.focus.as_ref() == Some(self)
    }
    /// Whether this or something inside it has focus.
    pub fn contains_focused(&self, window: &Window, _cx: &App) -> bool {
        self.is_focused(window) || window.focus_path().contains(&self.id)
    }
    /// Whether this or something around it has focus.
    pub fn within_focused(&self, window: &Window, _cx: &mut App) -> bool {
        self.is_focused(window)
            || window
                .focus
                .as_ref()
                .is_some_and(|focus| window.path_of(self.id).contains(&focus.id))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum WindowSignal {
    Bounds,
    Activation,
    Display,
    Visibility,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FocusSignal {
    Focus,
    Blur,
}

type On<E> = Rc<dyn Fn(&E, &mut Window, &mut App)>;
/// Everything one element listens for.
#[derive(Default)]
pub(crate) struct Listeners {
    pub actions: Vec<ActionListener>,
    pub capture_key_down: Vec<On<KeyDownEvent>>,
    pub key_down: Vec<On<KeyDownEvent>>,
    pub key_up: Vec<On<KeyUpEvent>>,
    pub modifiers: Vec<On<ModifiersChangedEvent>>,
    pub mouse_down: Vec<(Option<MouseButton>, On<MouseDownEvent>)>,
    pub mouse_up: Vec<(Option<MouseButton>, On<MouseUpEvent>)>,
    pub mouse_move: Vec<On<MouseMoveEvent>>,
    pub mouse_exit: Vec<On<MouseExitEvent>>,
    pub scroll: Vec<On<ScrollEvent>>,
    pub pinch: Vec<On<PinchEvent>>,
    pub click: Vec<On<ClickEvent>>,
    pub hover: Vec<On<bool>>,
    pub drop: Vec<(TypeId, Rc<dyn Fn(&dyn Any, &mut Window, &mut App)>)>,
}
impl Listeners {
    pub(crate) fn pointer(&self) -> bool {
        !(self.mouse_down.is_empty() && self.mouse_up.is_empty() && self.click.is_empty())
    }
}

/// An element as event dispatch sees it.
pub(crate) struct Node {
    pub parent: Option<usize>,
    pub focus: Option<FocusHandle>,
    /// Its place in Tab order, if it is a stop.
    pub tab: Option<isize>,
    pub context: Option<KeyContext>,
    pub on: Rc<Listeners>,
    /// Stops pointer events from reaching what is around and behind it.
    pub occlude: bool,
    /// One of Rune's own text fields: keys the app doesn't take go to Rune.
    pub text_field: bool,
    /// Where it is, once a layout has reported it.
    pub bounds: Cell<Bounds<Pixels>>,
}
impl Node {
    pub(crate) fn root() -> Self {
        Self {
            parent: None,
            focus: None,
            tab: None,
            context: None,
            on: Rc::default(),
            occlude: false,
            text_field: false,
            bounds: Cell::default(),
        }
    }
    /// Around a prompt: nothing reaches the window behind it.
    pub(crate) fn blocker() -> Self {
        Self {
            parent: Some(0),
            occlude: true,
            ..Self::root()
        }
    }
}
#[derive(Default)]
pub(crate) struct Frame {
    /// What a screen reader can press, by its element's key.
    pub a11y: RefCell<HashMap<String, (usize, Option<A11yListener>)>>,
    pub nodes: RefCell<Vec<Rc<Node>>>,
}
impl Frame {
    /// `node` and what is around it, innermost first.
    fn chain(&self, node: usize) -> Vec<Rc<Node>> {
        let nodes = self.nodes.borrow();
        let mut chain = Vec::new();
        let mut at = Some(node);
        while let Some(node) = at.and_then(|i| nodes.get(i)) {
            chain.push(node.clone());
            at = node.parent;
        }
        chain
    }
    /// The part of [`Self::chain`] a pointer event over `node` reaches.
    fn pointer_chain(&self, node: usize) -> Vec<Rc<Node>> {
        let mut chain = self.chain(node);
        if let Some(end) = chain.iter().position(|n| n.occlude) {
            chain.truncate(end + 1);
        }
        chain
    }
    fn find(&self, focus: FocusId) -> Option<usize> {
        self.nodes
            .borrow()
            .iter()
            .position(|n| n.focus.as_ref().is_some_and(|f| f.id == focus))
    }
}

type MouseListener = Rc<RefCell<dyn FnMut(&dyn Any, DispatchPhase, &mut Window, &mut App)>>;
pub(crate) type FrameCallback = Box<dyn FnOnce(&mut Window, &mut App)>;
pub(crate) type SignalListener = Box<dyn FnMut(&mut Window, &mut App) -> bool>;

/// A tooltip waiting to show, or showing.
pub(crate) struct Tooltip {
    pub anchor: String,
    pub build: Rc<dyn Fn(&mut Window, &mut App) -> AnyView>,
    pub view: Option<AnyView>,
    _timer: Option<Task<()>>,
}

pub struct Window {
    id: WindowId,
    pub(crate) root: Option<AnyView>,
    pub(crate) removed: bool,
    pub(crate) active: bool,
    pub(crate) visible: bool,
    pub(crate) native: Option<rune::WindowHandle>,
    /// The class it should get and hasn't yet.
    pub(crate) class: Option<String>,
    pub(crate) signals: Subscribers<WindowSignal, SignalListener>,
    pub(crate) focus_signals: Subscribers<(FocusSignal, FocusId), SignalListener>,
    pub(crate) title: Option<String>,
    pub(crate) told_title: Option<String>,
    pub(crate) display: Option<String>,
    pub(crate) size: Size<Pixels>,
    pub(crate) scale: f32,
    pub(crate) refresh: Option<Duration>,
    pub(crate) fullscreen: bool,
    pub(crate) set_fullscreen: Option<bool>,
    pub(crate) a11y: bool,
    pub(crate) dirty: bool,
    /// Entities the last drawn frame read.
    pub(crate) tracked: HashSet<EntityId>,
    pub(crate) frame: Rc<Frame>,
    /// The frame being drawn; events and focus go by the last whole one.
    pub(crate) next_nodes: Rc<Frame>,
    /// Handles of elements that can be focused but track none of their own.
    own_focus: HashMap<ElementKey, FocusHandle>,
    pub(crate) focus: Option<FocusHandle>,
    /// The focus the listeners last heard of, and the one Rune last heard of.
    told_focus: Option<FocusHandle>,
    pub(crate) rune_focus: Option<FocusHandle>,
    /// The text field Rune sends keys to, which lags behind `focus` until the field is on screen.
    pub(crate) field_focus: Option<FocusHandle>,
    focused_at: Option<Instant>,
    /// What was typed for the focused field before it had `field_focus`.
    pub(crate) early: VecDeque<Early>,
    pub(crate) keyboard_focus: bool,
    pub(crate) modifiers: Modifiers,
    pub(crate) pointer: Point<Pixels>,
    /// Whether `pointer` is where it is now. A window that opens under a pointer at rest, or that
    /// it comes back to, isn't told until it moves.
    pub(crate) pointer_known: bool,
    /// What the root scrolls instead of itself, for the gesture that told where the pointer is.
    pub(crate) wheel_to: Option<(Rc<Frame>, usize, Instant)>,
    pub(crate) pressed: Option<MouseButton>,
    pub(crate) down: Option<MouseDownEvent>,
    pub(crate) drag_over: Option<ElementKey>,
    pub(crate) prompt: Option<RenderablePromptHandle>,
    pub(crate) tooltip: Option<Tooltip>,
    pub(crate) next_frame: Vec<FrameCallback>,
    pub(crate) canvases: HashMap<ElementKey, CanvasState>,
    /// Views that draw nothing but a canvas, which repaint without the rest of the window.
    pub(crate) canvas_views: HashMap<EntityId, (AnyView, ElementKey)>,
    /// What last scrolled under the fingers, as it was drawn then.
    pub(crate) scrolling: Option<(Rc<Frame>, usize)>,
    pub(crate) fingers: Option<crate::fingers::Fingers>,
    /// The boxes with a side panel in them, or that had one.
    pub(crate) pushed: HashSet<ElementKey>,
    /// The boxes in which an unnamed child has had a named one next to it.
    pub(crate) mixed: HashSet<ElementKey>,
    pub(crate) canvas_dirty: HashSet<EntityId>,
    /// The canvas whose closures are running.
    pub(crate) painting: Option<ElementKey>,
    pub(crate) mask: Option<Bounds<Pixels>>,
    pub(crate) input: Option<(FocusId, Rc<dyn InputHandler>)>,
    prevent_default: bool,
}
impl Window {
    pub(crate) fn new(id: WindowId, options: &WindowOptions) -> Self {
        Self {
            id,
            root: None,
            removed: false,
            active: true,
            visible: true,
            native: None,
            class: None,
            signals: Default::default(),
            focus_signals: Default::default(),
            title: options
                .titlebar
                .as_ref()
                .and_then(|t| t.title.as_ref())
                .map(|t| t.to_string()),
            told_title: options
                .titlebar
                .as_ref()
                .and_then(|t| t.title.as_ref())
                .map(|t| t.to_string()),
            display: None,
            size: options
                .window_bounds
                .as_ref()
                .map_or(size(px(1280.0), px(820.0)), WindowBounds::size),
            scale: 1.0,
            refresh: None,
            fullscreen: false,
            set_fullscreen: None,
            a11y: false,
            dirty: true,
            tracked: HashSet::new(),
            frame: Rc::default(),
            next_nodes: Rc::default(),
            own_focus: HashMap::new(),
            focus: None,
            told_focus: None,
            rune_focus: None,
            field_focus: None,
            focused_at: None,
            early: VecDeque::new(),
            keyboard_focus: false,
            modifiers: Modifiers::default(),
            pointer: Point::default(),
            pointer_known: false,
            wheel_to: None,
            pressed: None,
            down: None,
            drag_over: None,
            prompt: None,
            tooltip: None,
            next_frame: Vec::new(),
            canvases: HashMap::new(),
            canvas_views: HashMap::new(),
            scrolling: None,
            fingers: None,
            pushed: HashSet::new(),
            mixed: HashSet::new(),
            canvas_dirty: HashSet::new(),
            painting: None,
            mask: None,
            input: None,
            prevent_default: false,
        }
    }
    pub(crate) fn id(&self) -> WindowId {
        self.id
    }
    pub(crate) fn entity_changed(&mut self, id: EntityId) {
        if self.canvas_views.contains_key(&id) {
            self.canvas_dirty.insert(id);
        } else if self.tracked.contains(&id) {
            self.dirty = true;
        }
    }

    pub fn window_handle(&self) -> AnyWindowHandle {
        AnyWindowHandle(self.id)
    }
    pub fn refresh(&mut self) {
        self.dirty = true;
    }
    pub fn defer(&self, cx: &mut App, f: impl FnOnce(&mut Window, &mut App) + 'static) {
        let id = self.id;
        cx.defer(move |cx| {
            let _ = cx.with_window(id, f);
        });
    }
    pub fn on_next_frame(&mut self, f: impl FnOnce(&mut Window, &mut App) + 'static) {
        self.next_frame.push(Box::new(f));
        self.dirty = true;
    }
    pub fn viewport_size(&self) -> Size<Pixels> {
        self.size
    }
    pub fn scale_factor(&self) -> f32 {
        self.scale
    }
    pub fn bounds(&self) -> Bounds<Pixels> {
        Bounds::new(Point::default(), self.size)
    }
    pub fn refresh_interval(&self, _cx: &App) -> Option<Duration> {
        self.refresh.or(Some(crate::platform::DEFAULT_REFRESH))
    }
    pub fn visibility(&self) -> WindowVisibility {
        if self.visible {
            WindowVisibility::Visible
        } else {
            WindowVisibility::Hidden
        }
    }
    pub fn is_window_active(&self) -> bool {
        self.active
    }
    pub fn is_fullscreen(&self) -> bool {
        self.fullscreen
    }
    pub fn toggle_fullscreen(&mut self) {
        self.fullscreen = !self.fullscreen;
        self.set_fullscreen = Some(self.fullscreen);
        self.dirty = true;
    }
    pub fn is_a11y_active(&self) -> bool {
        self.a11y
    }
    pub fn gpu_specs(&self) -> Option<GpuSpecs> {
        crate::surfaces::adapter()
    }
    pub fn activate_window(&self) {
        if let Some(native) = &self.native {
            native.focus();
        }
    }
    pub fn remove_window(&mut self) {
        self.removed = true;
    }
    pub fn set_window_title(&mut self, title: &str) {
        if self.title.as_deref() != Some(title) {
            self.title = Some(title.to_owned());
            self.dirty = true;
        }
    }
    pub fn set_app_id(&mut self, app_id: &str) {
        self.class = Some(app_id.to_owned());
        self.tell_class();
    }
    /// Sends the window's class once there is a window to send it for.
    pub(crate) fn tell_class(&mut self) {
        if let (Some(native), Some(class)) = (&self.native, &self.class)
            && crate::class::set(native, class)
        {
            self.class = None;
        }
    }
    pub fn mouse_position(&self) -> Point<Pixels> {
        self.pointer
    }
    pub fn modifiers(&self) -> Modifiers {
        self.modifiers
    }
    pub fn drop_image(&mut self, image: Arc<RenderImage>) -> Result<()> {
        crate::surfaces::unregister(image.id);
        Ok(())
    }
    pub fn has_active_prompt(&self) -> bool {
        self.prompt.is_some()
    }
    pub fn prompt<T: Clone + Into<PromptButton>>(
        &mut self,
        level: PromptLevel,
        message: &str,
        detail: Option<&str>,
        answers: &[T],
        cx: &mut App,
    ) -> oneshot::Receiver<usize> {
        let (answer, wait) = oneshot::channel();
        let buttons: Vec<PromptButton> = answers.iter().cloned().map(Into::into).collect();
        if let Some(build) = cx.prompt_builder.clone() {
            let handle = PromptHandle(answer);
            self.prompt = Some(build(level, message, detail, &buttons, handle, self, cx));
            self.dirty = true;
        }
        wait
    }
    pub fn on_a11y_action(
        &mut self,
        node: accesskit::NodeId,
        action: accesskit::Action,
        f: impl FnMut(Option<&accesskit::ActionData>, &mut Window, &mut App) + 'static,
    ) {
        crate::a11y::on_action(self.id, node, action, f);
    }
    pub fn insert_hitbox(&mut self, bounds: Bounds<Pixels>, _behavior: HitboxBehavior) -> Hitbox {
        let hovered = self
            .painting
            .and_then(|key| self.canvases.get_mut(&key))
            .map_or_else(Rc::default, |canvas| {
                canvas.takes_pointer = true;
                canvas.hovered.clone()
            });
        Hitbox { bounds, hovered }
    }
    pub fn set_cursor_style(&mut self, style: CursorStyle, _hitbox: &Hitbox) {
        if let Some(canvas) = self.painting_canvas() {
            canvas.next.cursor = Some(style);
        }
    }
    fn painting_canvas(&mut self) -> Option<&mut CanvasState> {
        let key = self.painting?;
        self.canvases.get_mut(&key)
    }
    pub fn with_content_mask<R>(
        &mut self,
        mask: Option<ContentMask<Pixels>>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let before = self.mask;
        if let Some(mask) = mask {
            self.mask = Some(before.map_or(mask.bounds, |b| b.intersect(&mask.bounds)));
        }
        let result = f(self);
        self.mask = before;
        result
    }
    pub fn paint_quad(&mut self, quad: PaintQuad) {
        if let Some(canvas) = self.painting_canvas() {
            canvas.next.quads.push(quad);
        }
    }
    /// Draws `image` over `bounds`, showing the part inside `clip`.
    pub fn paint_image(
        &mut self,
        clip: Bounds<Pixels>,
        bounds: Bounds<Pixels>,
        _corner_radii: Corners<Pixels>,
        image: Arc<RenderImage>,
        _frame_index: usize,
        _grayscale: bool,
    ) -> Result<()> {
        let clip = self.mask.map_or(clip, |mask| mask.intersect(&clip));
        if let Some(canvas) = self.painting_canvas() {
            canvas.next.images.push(PaintedImage {
                clip,
                bounds,
                image,
            });
        }
        Ok(())
    }
    pub fn handle_input<H: EntityInputHandler>(
        &mut self,
        focus: &FocusHandle,
        handler: ElementInputHandler<H>,
        _cx: &App,
    ) {
        if focus.is_focused(self) {
            self.input = Some((focus.id, Rc::new(handler)));
        }
    }
    pub(crate) fn input_handler(&self) -> Option<Rc<dyn InputHandler>> {
        let (id, handler) = self.input.as_ref()?;
        (self.focus.as_ref()?.id == *id).then(|| handler.clone())
    }
    /// The input method re-reads the caret on the next frame either way.
    pub fn notify_text_input_changed(&self, _focus: &FocusHandle) {}
    pub fn notify_text_selection_changed(&self, _focus: &FocusHandle) {}
    /// Listens for as long as the canvas that is painting keeps this frame.
    pub fn on_mouse_event<E: 'static>(
        &mut self,
        mut f: impl FnMut(&E, DispatchPhase, &mut Window, &mut App) + 'static,
    ) {
        let kind = TypeId::of::<E>();
        if let Some(canvas) = self.painting_canvas() {
            canvas.listeners.push((
                kind,
                Rc::new(RefCell::new(
                    move |event: &dyn Any, phase, window: &mut Window, cx: &mut App| {
                        if let Some(event) = event.downcast_ref::<E>() {
                            f(event, phase, window, cx);
                        }
                    },
                )),
            ));
        }
    }

    pub fn focused(&self, _cx: &App) -> Option<FocusHandle> {
        self.focus.clone()
    }
    pub fn blur(&mut self) {
        self.set_focus(None);
    }
    pub(crate) fn set_focus(&mut self, focus: Option<FocusHandle>) {
        if self.focus != focus {
            self.focus = focus;
            self.focused_at = Some(Instant::now());
            self.early.clear();
            self.keyboard_focus = false;
            self.dirty = true;
        }
    }
    /// Whether a text field was just focused and isn't on screen yet, so that Rune would lose what
    /// is typed. One that never shows up mustn't keep the keyboard.
    fn field_is_coming(&self) -> bool {
        self.focus.as_ref().is_some_and(|f| f.text)
            && self.field_focus != self.focus
            && self.focused_at.is_some_and(|at| at.elapsed() < FIELD_SHOWS)
    }
    /// Keeps `typed` for the field that is coming, if there is one.
    pub(crate) fn hold_early(&mut self, typed: Early) -> bool {
        if !self.field_is_coming() {
            self.early.clear();
            return false;
        }
        if let Early::Key(_, KeyDownEvent { keystroke, .. }) = &typed {
            let m = &keystroke.modifiers;
            let shortcut = m.control || m.alt || m.platform;
            if keystroke.key == "escape" || shortcut && self.early.is_empty() {
                return false;
            }
        }
        self.early.push_back(typed);
        // Rune forgets that a field asked for the focus when a key is pressed.
        self.rune_focus = None;
        self.dirty = true;
        true
    }
    fn path_of(&self, focus: FocusId) -> Vec<FocusId> {
        self.frame.find(focus).map_or_else(Vec::new, |node| {
            self.frame
                .chain(node)
                .iter()
                .filter_map(|n| n.focus.as_ref().map(FocusHandle::id))
                .collect()
        })
    }
    pub(crate) fn focus_path(&self) -> Vec<FocusId> {
        self.focus
            .as_ref()
            .map_or_else(Vec::new, |f| self.path_of(f.id))
    }
    pub(crate) fn own_focus(&mut self, key: ElementKey) -> FocusHandle {
        self.own_focus
            .entry(key)
            .or_insert_with(FocusHandle::new)
            .clone()
    }
    pub(crate) fn shows_focus(&self, focus: &FocusHandle) -> bool {
        self.keyboard_focus && self.focus.as_ref() == Some(focus)
    }
    /// Moves focus to the next (or previous) tab stop.
    pub(crate) fn step_focus(&mut self, back: bool) -> bool {
        let mut stops: Vec<(isize, usize, FocusHandle)> = self
            .frame
            .nodes
            .borrow()
            .iter()
            .enumerate()
            .filter_map(|(i, n)| Some((n.tab?, i, n.focus.clone()?)))
            .collect();
        stops.sort_by_key(|(tab, i, _)| (*tab, *i));
        if stops.is_empty() {
            return false;
        }
        let at = stops
            .iter()
            .position(|(.., f)| self.focus.as_ref() == Some(f));
        let next = match (at, back) {
            (Some(at), false) => (at + 1) % stops.len(),
            (Some(at), true) => (at + stops.len() - 1) % stops.len(),
            (None, false) => 0,
            (None, true) => stops.len() - 1,
        };
        self.set_focus(Some(stops.swap_remove(next).2));
        self.keyboard_focus = true;
        true
    }

    /// Tells the focus listeners about a change since the last call.
    pub(crate) fn signal_focus(&mut self, cx: &mut App) {
        for _ in 0..8 {
            if self.told_focus == self.focus {
                return;
            }
            let before = std::mem::replace(&mut self.told_focus, self.focus.clone());
            let signals = self.focus_signals.clone();
            if let Some(before) = before {
                signals.call(&(FocusSignal::Blur, before.id), |f| f(self, cx));
            }
            if let Some(focus) = self.told_focus.clone() {
                signals.call(&(FocusSignal::Focus, focus.id), |f| f(self, cx));
            }
        }
    }
    pub(crate) fn signal(&mut self, signal: WindowSignal, cx: &mut App) {
        let signals = self.signals.clone();
        signals.call(&signal, |f| f(self, cx));
    }

    // --- Dispatch ---

    fn run<E>(&mut self, listeners: &[On<E>], event: &E, cx: &mut App) -> bool {
        for listener in listeners {
            listener(event, self, cx);
            if !cx.propagate {
                return false;
            }
        }
        true
    }

    /// Sends `event` to the canvases' listeners; false once one stopped it.
    fn canvas_event(&mut self, event: &dyn Any, phase: DispatchPhase, cx: &mut App) -> bool {
        let kind = event.type_id();
        let listeners: Vec<MouseListener> = self
            .canvases
            .values()
            .flat_map(|c| &c.listeners)
            .filter(|(k, _)| *k == kind)
            .map(|(_, f)| f.clone())
            .collect();
        for listener in listeners {
            // A listener that re-enters is not called again.
            if let Ok(mut listener) = listener.try_borrow_mut() {
                listener(event, phase, self, cx);
            }
            if !cx.propagate {
                return false;
            }
        }
        true
    }

    /// One event through window listeners and then up from `node`. False once something stopped it.
    fn bubble<E: 'static>(
        &mut self,
        node: usize,
        event: &E,
        cx: &mut App,
        mut on_node: impl FnMut(&mut Self, &Rc<Node>, &mut App) -> bool,
    ) -> bool {
        cx.propagate = true;
        let frame = self.frame.clone();
        if !self.canvas_event(event, DispatchPhase::Capture, cx) {
            return false;
        }
        for node in frame.pointer_chain(node) {
            if !on_node(self, &node, cx) {
                return false;
            }
        }
        self.canvas_event(event, DispatchPhase::Bubble, cx)
    }

    pub(crate) fn mouse_down(&mut self, node: usize, event: &MouseDownEvent, cx: &mut App) {
        self.tooltip = None;
        self.prevent_default = false;
        self.pressed = Some(event.button);
        self.point_at(event.position);
        self.bubble(node, event, cx, |window, node, cx| {
            for (button, listener) in &node.on.mouse_down {
                if button.is_none_or(|b| b == event.button) {
                    listener(event, window, cx);
                    if !cx.propagate {
                        return false;
                    }
                }
            }
            // As in GPUI, a click focuses the innermost element that tracks focus.
            if let Some(focus) = node.focus.as_ref().filter(|_| !window.prevent_default) {
                window.set_focus(Some(focus.clone()));
                window.prevent_default = true;
            }
            true
        });
    }
    pub fn prevent_default(&mut self) {
        self.prevent_default = true;
    }
    /// `inside`: whether the pointer is still over the node it went down on.
    pub(crate) fn mouse_up(
        &mut self,
        node: usize,
        down: &MouseDownEvent,
        event: &MouseUpEvent,
        inside: bool,
        cx: &mut App,
    ) {
        self.pressed = None;
        self.point_at(event.position);
        // Released elsewhere, only the root still knows the pointer is over it.
        let from = if inside { node } else { 0 };
        self.bubble(from, event, cx, |window, node, cx| {
            for (button, listener) in &node.on.mouse_up {
                if button.is_none_or(|b| b == event.button) {
                    listener(event, window, cx);
                    if !cx.propagate {
                        return false;
                    }
                }
            }
            true
        });
        if inside && event.button == MouseButton::Left {
            let click = ClickEvent::Mouse(MouseClickEvent {
                down: down.clone(),
                up: event.clone(),
            });
            self.click(node, &click, cx);
        }
    }
    pub(crate) fn click(&mut self, node: usize, click: &ClickEvent, cx: &mut App) {
        cx.propagate = true;
        let frame = self.frame.clone();
        for node in frame.pointer_chain(node) {
            if !self.run(&node.on.click, click, cx) {
                return;
            }
        }
    }
    fn move_event(&self) -> MouseMoveEvent {
        MouseMoveEvent {
            position: self.pointer,
            pressed_button: self.pressed,
            modifiers: self.modifiers,
        }
    }
    /// The pointer moved, as the root sees it. A press that is held reports each move twice.
    pub(crate) fn moved(&mut self, position: Point<Pixels>, cx: &mut App) {
        if self.pointer != position || !self.pointer_known {
            self.point_at(position);
            self.move_again(cx);
        }
    }
    /// What the pointer is over changed under it.
    pub(crate) fn move_again(&mut self, cx: &mut App) {
        let event = self.move_event();
        self.bubble(0, &event, cx, |_, _, _| true);
    }
    /// The pointer moved over `node`.
    pub(crate) fn moved_over(&mut self, node: usize, position: Point<Pixels>, cx: &mut App) {
        self.point_at(position);
        let event = self.move_event();
        let on = self.frame.nodes.borrow().get(node).map(|n| n.on.clone());
        if let Some(on) = on {
            cx.propagate = true;
            self.run(&on.mouse_move, &event, cx);
        }
    }
    /// Rune scrolled `node` itself.
    pub(crate) fn scrolled(&mut self, node: usize, cx: &mut App) {
        let event = ScrollEvent {
            position: self.pointer,
            modifiers: self.modifiers,
            ..ScrollEvent::default()
        };
        let on = self.frame.nodes.borrow().get(node).map(|n| n.on.clone());
        if let Some(on) = on {
            cx.propagate = true;
            self.run(&on.scroll, &event, cx);
        }
    }
    /// Drops what is being dragged on `node`.
    pub(crate) fn drop_on(&mut self, node: usize, cx: &mut App) {
        self.drag_over = None;
        self.dirty = true;
        let Some(drag) = cx.drag.take() else { return };
        let on = self.frame.nodes.borrow().get(node).map(|n| n.on.clone());
        let Some(on) = on else { return };
        for (kind, f) in &on.drop {
            if *kind == (*drag.value).type_id() {
                f(&*drag.value, self, cx);
            }
        }
    }
    /// A canvas has its place, or a new one.
    pub(crate) fn canvas_laid_out(&mut self, key: ElementKey, bounds: Bounds<Pixels>) {
        let Some(canvas) = self.canvases.get_mut(&key) else {
            return;
        };
        if canvas.bounds == Some(bounds) {
            return;
        }
        canvas.bounds = Some(bounds);
        let view = self
            .canvas_views
            .iter()
            .find(|(_, (_, k))| *k == key)
            .map(|(id, _)| *id);
        match view {
            Some(view) => {
                self.canvas_dirty.insert(view);
            }
            None => self.dirty = true,
        }
    }
    pub(crate) fn mouse_exit(&mut self, cx: &mut App) {
        let event = MouseExitEvent {
            position: self.pointer,
            pressed_button: self.pressed,
            modifiers: self.modifiers,
        };
        self.bubble(0, &event, cx, |window, node, cx| {
            window.run(&node.on.mouse_exit, &event, cx)
        });
        self.pointer_known = false;
    }
    /// Whether `node` or something around it wants to hear of scrolling.
    pub(crate) fn hears_scroll(&self, frame: &Frame, node: usize) -> bool {
        let nodes = frame.nodes.borrow();
        std::iter::successors(nodes.get(node), |node| nodes.get(node.parent?))
            .any(|node| !node.on.scroll.is_empty())
    }
    /// Whether something took the event.
    pub(crate) fn scroll(&mut self, node: usize, event: &ScrollEvent, cx: &mut App) -> bool {
        self.tooltip = None;
        let mut heard = false;
        let more = self.bubble(node, event, cx, |window, node, cx| {
            heard |= !node.on.scroll.is_empty();
            window.run(&node.on.scroll, event, cx)
        });
        heard || !more
    }
    pub(crate) fn pointer(&self) -> Point<Pixels> {
        self.pointer
    }
    pub(crate) fn point_at(&mut self, position: Point<Pixels>) {
        (self.pointer, self.pointer_known) = (position, true);
    }
    /// [`Self::scroll`] for a node of a frame that may have been replaced since.
    pub(crate) fn scroll_in(
        &mut self,
        frame: Rc<Frame>,
        node: usize,
        event: &ScrollEvent,
        cx: &mut App,
    ) -> bool {
        let now = std::mem::replace(&mut self.frame, frame);
        let heard = self.scroll(node, event, cx);
        self.frame = now;
        heard
    }
    /// Fingers rest on the touchpad again: whatever glides on from the last scroll stops.
    pub(crate) fn rest(&mut self, cx: &mut App) {
        let Some((frame, node)) = self.scrolling.take() else {
            return;
        };
        let event = ScrollEvent {
            position: self.pointer,
            delta: ScrollDelta::Pixels(Point::default()),
            modifiers: self.modifiers,
            touch_phase: TouchPhase::Started,
            source: ScrollSource::Pointer,
        };
        self.scroll_in(frame, node, &event, cx);
    }
    pub(crate) fn pinch(&mut self, node: usize, event: &PinchEvent, cx: &mut App) {
        self.bubble(node, event, cx, |window, node, cx| {
            window.run(&node.on.pinch, event, cx)
        });
    }
    pub(crate) fn hover(&mut self, node: usize, inside: bool, cx: &mut App) {
        let on = self.frame.nodes.borrow().get(node).map(|n| n.on.clone());
        if let Some(on) = on {
            cx.propagate = true;
            for listener in &on.hover {
                listener(&inside, self, cx);
            }
        }
    }

    fn key_chain(&self) -> Vec<Rc<Node>> {
        let node = self
            .focus
            .as_ref()
            .and_then(|f| self.frame.find(f.id))
            .unwrap_or(0);
        self.frame.chain(node)
    }
    pub(crate) fn text_field(&self) -> bool {
        self.key_chain().first().is_some_and(|n| n.text_field)
    }
    /// A key press. Whether the app took it, so it must not reach Rune's focused text field.
    pub(crate) fn key_down(&mut self, event: &KeyDownEvent, cx: &mut App) -> bool {
        self.tooltip = None;
        let chain = self.key_chain();
        let contexts: Vec<KeyContext> = chain
            .iter()
            .rev()
            .filter_map(|n| n.context.clone())
            .collect();
        let action = {
            let keymap = cx.keymap.borrow();
            // The deepest context wins, and a later binding over an earlier one.
            keymap
                .iter()
                .enumerate()
                .filter(|(_, b)| event.keystroke.matches(&b.keystroke))
                .filter_map(|(i, b)| {
                    let depth = match &b.context {
                        None => 0,
                        Some(name) => 1 + contexts.iter().rposition(|c| c.contains(name))?,
                    };
                    Some((depth, i, b.action.boxed_clone()))
                })
                .max_by_key(|(depth, i, _)| (*depth, *i))
                .map(|(.., action)| action)
        };
        cx.propagate = true;
        let stroke = KeystrokeEvent {
            keystroke: event.keystroke.clone(),
            input_preference: InputPreference::KeyBindings,
            action: action.as_ref().map(|a| a.boxed_clone()),
            context_stack: contexts,
        };
        let interceptors = cx.interceptors.clone();
        interceptors.call(&(), |f| {
            if cx.propagate {
                f(&stroke, self, cx);
            }
            true
        });
        if !cx.propagate {
            return true;
        }
        if let Some(action) = action
            && self.dispatch_action_from(&chain, &*action, cx)
        {
            return true;
        }
        cx.propagate = true;
        for node in chain.iter().rev() {
            if !self.run(&node.on.capture_key_down, event, cx) {
                return true;
            }
        }
        for node in &chain {
            if !self.run(&node.on.key_down, event, cx) {
                return true;
            }
        }
        let k = &event.keystroke;
        let plain = !(k.modifiers.control || k.modifiers.alt || k.modifiers.platform);
        if plain && k.key == "tab" {
            return self.step_focus(k.modifiers.shift);
        }
        if chain.first().is_some_and(|n| n.text_field) {
            return false;
        }
        if let Some(handler) = self.input_handler() {
            if plain
                && let Some(text) = &k.key_char
                && handler.accepts_text(self, cx)
            {
                handler.commit(text, self, cx);
            }
            return true;
        }
        let button = match k.key.as_str() {
            "enter" => Some(KeyboardButton::Enter),
            "space" => Some(KeyboardButton::Space),
            _ => None,
        };
        if plain
            && let Some(button) = button
            && let Some(node) = chain
                .first()
                .filter(|n| n.focus.is_some() && !n.on.click.is_empty())
        {
            let click = ClickEvent::Keyboard(KeyboardClickEvent {
                button,
                bounds: node.bounds.get(),
            });
            self.run(&node.on.click, &click, cx);
            return true;
        }
        false
    }
    pub(crate) fn key_up(&mut self, event: &KeyUpEvent, cx: &mut App) {
        cx.propagate = true;
        for node in self.key_chain() {
            if !self.run(&node.on.key_up, event, cx) {
                return;
            }
        }
    }
    pub(crate) fn modifiers_changed(&mut self, modifiers: Modifiers, cx: &mut App) {
        self.modifiers = modifiers;
        let event = ModifiersChangedEvent {
            modifiers,
            capslock: Capslock::default(),
        };
        cx.propagate = true;
        for node in self.key_chain() {
            if !self.run(&node.on.modifiers, &event, cx) {
                return;
            }
        }
    }
    /// Whether a listener for `action` handled it.
    fn dispatch_action_from(
        &mut self,
        chain: &[Rc<Node>],
        action: &dyn Action,
        cx: &mut App,
    ) -> bool {
        let kind = action.as_any().type_id();
        for node in chain {
            for (listens, listener) in &node.on.actions {
                if *listens == kind {
                    // An action stops where it is handled, unless the listener propagates it.
                    cx.propagate = false;
                    listener(action.as_any(), self, cx);
                    if !cx.propagate {
                        return true;
                    }
                }
            }
        }
        false
    }
    pub fn dispatch_action(&mut self, action: Box<dyn Action>, cx: &mut App) {
        let id = self.id;
        cx.defer(move |cx| {
            let _ = cx.with_window(id, |window, cx| {
                let chain = window.key_chain();
                window.dispatch_action_from(&chain, &*action, cx);
            });
        });
    }

    // --- Tooltips ---

    pub(crate) fn tooltip_hover(
        &mut self,
        anchor: &str,
        build: &Rc<dyn Fn(&mut Window, &mut App) -> AnyView>,
        inside: bool,
        cx: &mut App,
    ) {
        const DELAY: Duration = Duration::from_millis(450);
        if !inside {
            if self.tooltip.as_ref().is_some_and(|t| t.anchor == anchor) {
                self.dirty |= self.tooltip.take().is_some_and(|t| t.view.is_some());
            }
            return;
        }
        // Moving from one control to its neighbour shows the next tooltip at once.
        let warm = self.tooltip.as_ref().is_some_and(|t| t.view.is_some());
        let window = self.window_handle();
        let name = anchor.to_owned();
        let timer = cx.spawn(async move |cx| {
            if !warm {
                cx.background_executor().timer(DELAY).await;
            }
            let _ = window.update(cx, |_, window, cx| {
                let Some(build) = window
                    .tooltip
                    .as_ref()
                    .filter(|t| t.anchor == name)
                    .map(|t| t.build.clone())
                else {
                    return;
                };
                let view = build(window, cx);
                if let Some(tooltip) = &mut window.tooltip {
                    tooltip.view = Some(view);
                    window.dirty = true;
                }
            });
        });
        self.tooltip = Some(Tooltip {
            anchor: anchor.to_owned(),
            build: build.clone(),
            view: None,
            _timer: Some(timer),
        });
    }
}

impl AppContext for (&mut Window, &mut App) {
    fn new<T: 'static>(&mut self, build: impl FnOnce(&mut Context<T>) -> T) -> Entity<T> {
        self.1.new(build)
    }
    fn update_entity<T: 'static, R>(
        &mut self,
        entity: &Entity<T>,
        f: impl FnOnce(&mut T, &mut Context<T>) -> R,
    ) -> R {
        self.1.update_entity(entity, f)
    }
    fn read_entity<T: 'static, R>(&self, entity: &Entity<T>, f: impl FnOnce(&T, &App) -> R) -> R {
        self.1.read_entity(entity, f)
    }
    fn update_window<R>(
        &mut self,
        window: AnyWindowHandle,
        f: impl FnOnce(AnyView, &mut Window, &mut App) -> R,
    ) -> Result<R> {
        self.1.update_window(window, f)
    }
    fn window_of(&self, _: EntityId) -> Option<AnyWindowHandle> {
        Some(self.0.window_handle())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HitboxBehavior {
    #[default]
    Normal,
    BlockMouse,
}
#[derive(Clone, Debug)]
pub struct Hitbox {
    pub bounds: Bounds<Pixels>,
    hovered: Rc<Cell<bool>>,
}
impl Hitbox {
    pub fn is_hovered(&self, _window: &Window) -> bool {
        self.hovered.get()
    }
    pub fn should_handle_scroll(&self, _window: &Window) -> bool {
        self.hovered.get()
    }
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContentMask<T: Clone + std::fmt::Debug + Default + PartialEq> {
    pub bounds: Bounds<T>,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaintQuad {
    pub(crate) bounds: Bounds<Pixels>,
    pub(crate) color: Background,
}
pub fn fill(bounds: impl Into<Bounds<Pixels>>, color: impl Into<Background>) -> PaintQuad {
    PaintQuad {
        bounds: bounds.into(),
        color: color.into(),
    }
}
#[derive(Clone, Debug)]
pub(crate) struct PaintedImage {
    pub clip: Bounds<Pixels>,
    pub bounds: Bounds<Pixels>,
    pub image: Arc<RenderImage>,
}

/// Something with a picture of itself.
pub trait Render: 'static + Sized {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement;
}
pub trait RenderOnce: 'static {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement;
}

type RenderFn = fn(&AnyEntity, &mut Window, &mut App) -> AnyElement;
/// A view with its type erased.
#[derive(Clone)]
pub struct AnyView {
    entity: AnyEntity,
    render: RenderFn,
    pub(crate) style: Option<Box<StyleRefinement>>,
}
impl<V: Render> Entity<V> {
    /// Rune redraws only what changed, so this only gives the view's box its style.
    pub fn cached(self, style: StyleRefinement) -> AnyView {
        AnyView::from(self).cached(style)
    }
}
impl AnyView {
    pub fn entity_id(&self) -> EntityId {
        self.entity.entity_id()
    }
    pub fn downcast<T: 'static>(self) -> std::result::Result<Entity<T>, Self> {
        let render = self.render;
        self.entity.downcast().map_err(|entity| Self {
            entity,
            render,
            style: None,
        })
    }
    /// GPUI replays the last paint of a cached view. Here it only names the view's outer size.
    pub fn cached(mut self, style: StyleRefinement) -> Self {
        self.style = Some(Box::new(style));
        self
    }
    pub(crate) fn render(&self, window: &mut Window, cx: &mut App) -> AnyElement {
        (self.render)(&self.entity, window, cx)
    }
}
impl<V: Render> From<Entity<V>> for AnyView {
    fn from(view: Entity<V>) -> Self {
        Self {
            entity: view.into_any(),
            render: |entity, window, cx| {
                let Ok(view) = entity.clone().downcast::<V>() else {
                    unreachable!("a view keeps its type");
                };
                view.update(cx, |view, cx| view.render(window, cx).into_any_element())
            },
            style: None,
        }
    }
}

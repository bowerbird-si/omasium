//! GPUI's elements, each turned into a Rune `El`.
use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, Weak};

use rune::{DragPayload, El, Shadow, Span, SurfaceFit, el, icon, rich, row, text};

use crate::color::rune_color;
use crate::host::{self, Host};
use crate::look::{self, Hint};
use crate::platform::ImageFormat;
use crate::window::{Listeners, Node, PaintedImage};
use crate::*;

/// Where an element is in the tree, hashed: stable for as long as the ids and order around it are.
pub(crate) type ElementKey = u64;

fn join(path: u64, part: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    (path, part).hash(&mut hasher);
    hasher.finish()
}
pub(crate) fn key_name(key: ElementKey) -> String {
    format!("e{key:x}")
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ElementId {
    Name(SharedString),
    Integer(u64),
    Numbered(SharedString, u64),
    Pair(SharedString, SharedString),
}
impl std::fmt::Display for ElementId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Name(name) => write!(f, "{name}"),
            Self::Integer(n) => write!(f, "{n}"),
            Self::Numbered(name, n) => write!(f, "{name}-{n}"),
            Self::Pair(a, b) => write!(f, "{a}-{b}"),
        }
    }
}
impl From<&'static str> for ElementId {
    fn from(name: &'static str) -> Self {
        Self::Name(name.into())
    }
}
impl From<String> for ElementId {
    fn from(name: String) -> Self {
        Self::Name(name.into())
    }
}
impl From<SharedString> for ElementId {
    fn from(name: SharedString) -> Self {
        Self::Name(name)
    }
}
macro_rules! numbered_ids {
    ($($n:ty)*) => {$(
        impl From<$n> for ElementId {
            fn from(n: $n) -> Self { Self::Integer(n as u64) }
        }
        impl From<(&'static str, $n)> for ElementId {
            fn from((name, n): (&'static str, $n)) -> Self { Self::Numbered(name.into(), n as u64) }
        }
        impl From<(SharedString, $n)> for ElementId {
            fn from((name, n): (SharedString, $n)) -> Self { Self::Numbered(name, n as u64) }
        }
    )*};
}
numbered_ids!(usize u64 u32 i32);
impl From<(&'static str, EntityId)> for ElementId {
    fn from((name, id): (&'static str, EntityId)) -> Self {
        Self::Numbered(name.into(), id.as_u64())
    }
}
impl From<(&'static str, SharedString)> for ElementId {
    fn from((a, b): (&'static str, SharedString)) -> Self {
        Self::Pair(a.into(), b)
    }
}
impl From<(&'static str, String)> for ElementId {
    fn from((a, b): (&'static str, String)) -> Self {
        Self::Pair(a.into(), b.into())
    }
}

/// What lowering an element needs from around it.
pub struct Lower<'a> {
    pub window: &'a mut Window,
    pub app: &'a mut App,
    pub(crate) host: &'a Host,
    pub(crate) text: TextStyle,
    /// Hash of the ids around, and of every step down to here.
    pub(crate) scope: u64,
    pub(crate) place: u64,
    /// The innermost [`Node`] around.
    pub(crate) node: usize,
    /// How the parent lays out: as a flex box, and in a column.
    flex: bool,
    column: bool,
    /// How the element just lowered comes and goes.
    pub(crate) hint: Option<Hint>,
    /// Whether the element to lower moves as one, with nothing in it moving on its own.
    still: bool,
}
impl<'a> Lower<'a> {
    pub(crate) fn new(window: &'a mut Window, app: &'a mut App, host: &'a Host) -> Self {
        let place = window.id().as_u64();
        Self {
            window,
            app,
            host,
            text: TextStyle::default(),
            scope: place,
            place,
            node: 0,
            flex: false,
            column: true,
            hint: None,
            still: false,
        }
    }
    pub(crate) fn push_node(&mut self, node: Node) -> usize {
        let mut nodes = self.window.next_nodes.nodes.borrow_mut();
        nodes.push(Rc::new(node));
        nodes.len() - 1
    }
    /// The colour text here is drawn in, for native Rune views.
    pub fn text_color(&self) -> rune::Color {
        rune_color(self.text.color)
    }
    /// Lowers `child` as this place's child number `index`.
    pub fn child(&mut self, index: usize, child: AnyElement) -> El {
        let place = self.place;
        self.place = match child.0.name() {
            Some(name) => join(place, ("named", name)),
            None => join(place, index),
        };
        self.hint = None;
        let el = child.0.lower(self);
        self.place = place;
        el
    }
}

pub trait Element: 'static {
    fn lower(self: Box<Self>, cx: &mut Lower) -> El;
    /// Gives a canvas back to a view that repaints without a rebuild.
    fn into_canvas(self: Box<Self>) -> Option<Canvas> {
        None
    }
    #[doc(hidden)]
    fn canvas(&self) -> bool {
        false
    }
    /// What tells this from its siblings, for an element that has more than its place.
    #[doc(hidden)]
    fn name(&self) -> Option<u64> {
        None
    }
}
pub struct AnyElement(Box<dyn Element>);
impl AnyElement {
    pub fn new(element: impl Element) -> Self {
        Self(Box::new(element))
    }
    pub(crate) fn lower(self, cx: &mut Lower) -> El {
        self.0.lower(cx)
    }
    pub(crate) fn into_canvas(self) -> Option<Canvas> {
        self.0.into_canvas()
    }
}

pub trait IntoElement: Sized {
    fn into_any_element(self) -> AnyElement;
}
impl IntoElement for AnyElement {
    fn into_any_element(self) -> AnyElement {
        self
    }
}
macro_rules! into_element {
    ($($t:ty)*) => {$(
        impl IntoElement for $t {
            fn into_any_element(self) -> AnyElement { AnyElement::new(self) }
        }
    )*};
}
into_element!(Div Svg Img Canvas StyledText InteractiveText SharedString Native AnyView);
impl IntoElement for &'static str {
    fn into_any_element(self) -> AnyElement {
        AnyElement::new(SharedString::from(self))
    }
}
impl IntoElement for String {
    fn into_any_element(self) -> AnyElement {
        AnyElement::new(SharedString::from(self))
    }
}
impl<V: Render> IntoElement for Entity<V> {
    fn into_any_element(self) -> AnyElement {
        AnyElement::new(AnyView::from(self))
    }
}
/// What `#[derive(IntoElement)]` wraps a [`RenderOnce`] in.
#[doc(hidden)]
pub struct Component<T>(pub T);
impl<T: RenderOnce> Element for Component<T> {
    fn lower(self: Box<Self>, cx: &mut Lower) -> El {
        let inner = self.0.render(cx.window, cx.app).into_any_element();
        inner.lower(cx)
    }
}

/// A Rune element used as is, for the views that are drawn natively.
#[allow(clippy::type_complexity)]
pub struct Native(Box<dyn FnOnce(&mut Lower) -> El>);
pub fn native(build: impl FnOnce(&mut Lower) -> El + 'static) -> Native {
    Native(Box::new(build))
}
impl Element for Native {
    fn lower(self: Box<Self>, cx: &mut Lower) -> El {
        (self.0)(cx)
    }
}

impl Element for AnyView {
    fn lower(self: Box<Self>, cx: &mut Lower) -> El {
        let id = self.entity_id();
        let window = cx.window.id();
        cx.app.drawn_in.insert(id, window);
        let (scope, place) = (cx.scope, cx.place);
        cx.scope = join(scope, id);
        cx.place = cx.scope;
        let drawn = self.render(cx.window, cx.app);
        let out = match drawn.0.canvas() {
            true => {
                let canvas = drawn.into_canvas().expect("checked");
                cx.window
                    .canvas_views
                    .insert(id, ((*self).clone(), cx.place));
                Box::new(canvas).lower(cx)
            }
            false => drawn.lower(cx),
        };
        (cx.scope, cx.place) = (scope, place);
        match self.style {
            Some(mut style) => {
                if let Some(look) = look::installed() {
                    let mut part = look::Part {
                        id: None,
                        role: None,
                        toggled: None,
                        label: &mut None,
                        style: &mut style,
                        hover: None,
                        children: &mut Vec::new(),
                        option_of: None,
                        framed: None,
                    };
                    (look.restyle)(&mut part, cx.app);
                }
                size_el(el(), &style, cx).child(out)
            }
            None => out,
        }
    }
    fn name(&self) -> Option<u64> {
        Some(join(1, self.entity_id()))
    }
}
pub trait FluentBuilder {
    fn map<U>(self, f: impl FnOnce(Self) -> U) -> U
    where
        Self: Sized,
    {
        f(self)
    }
    fn when(self, on: bool, f: impl FnOnce(Self) -> Self) -> Self
    where
        Self: Sized,
    {
        if on { f(self) } else { self }
    }
    fn when_some<T>(self, value: Option<T>, f: impl FnOnce(Self, T) -> Self) -> Self
    where
        Self: Sized,
    {
        match value {
            Some(value) => f(self, value),
            None => self,
        }
    }
    fn when_none<T>(self, value: &Option<T>, f: impl FnOnce(Self) -> Self) -> Self
    where
        Self: Sized,
    {
        if value.is_none() { f(self) } else { self }
    }
}
impl<T: IntoElement> FluentBuilder for T {}
impl FluentBuilder for StyleRefinement {}

pub trait ParentElement: Sized {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>);
    fn child(mut self, child: impl IntoElement) -> Self {
        self.extend([child.into_any_element()]);
        self
    }
    fn children(mut self, children: impl IntoIterator<Item = impl IntoElement>) -> Self {
        self.extend(children.into_iter().map(IntoElement::into_any_element));
        self
    }
}

type TooltipFn = Rc<dyn Fn(&mut Window, &mut App) -> AnyView>;
type DragOver = Box<dyn Fn(StyleRefinement, &dyn Any, &mut Window, &mut App) -> StyleRefinement>;
pub(crate) type A11yListener =
    RefCell<Box<dyn FnMut(Option<&accesskit::ActionData>, &mut Window, &mut App)>>;
type Subtree = Box<dyn FnOnce(&mut A11ySubtreeBuilder)>;

/// Something being dragged within the app.
pub(crate) struct Drag {
    pub value: Rc<dyn Any>,
    pub view: AnyView,
}
#[derive(Clone)]
pub(crate) struct DragSource {
    pub value: Rc<dyn Any>,
    pub view: Rc<dyn Fn(&mut Window, &mut App) -> AnyView>,
    #[allow(clippy::type_complexity)]
    pub files: Option<Rc<dyn Fn(&mut Window, &mut App) -> Option<ExternalDragPayload>>>,
}

/// An element with a node reports hovering it, and shows the tooltip that is set.
#[derive(Default)]
pub struct Interactivity {
    id: Option<ElementId>,
    style: StyleRefinement,
    hover: Option<Box<StyleRefinement>>,
    active: Option<Box<StyleRefinement>>,
    focus_visible: Option<Box<StyleRefinement>>,
    group: bool,
    group_hover: Option<Box<StyleRefinement>>,
    drag_over: Vec<(TypeId, DragOver)>,
    drag: Option<DragSource>,
    on: Listeners,
    tooltip: Option<TooltipFn>,
    focus: Option<FocusHandle>,
    focusable: bool,
    tab_stop: Option<bool>,
    tab_index: Option<isize>,
    context: Option<KeyContext>,
    occlude: bool,
    scroll: Option<ScrollHandle>,
    role: Option<accesskit::Role>,
    label: Option<SharedString>,
    toggled: Option<bool>,
    subtree: Option<Subtree>,
    a11y_click: Option<A11yListener>,
}

#[derive(Default)]
pub struct Div {
    inner: Interactivity,
    children: Vec<AnyElement>,
}
/// GPUI's marker for an element with an id. Here every `div` can have state.
pub type Stateful<T> = T;
pub fn div() -> Div {
    Div::default()
}
impl Styled for Div {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.inner.style
    }
}
impl ParentElement for Div {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}
impl InteractiveElement for Div {
    fn interactivity(&mut self) -> &mut Interactivity {
        &mut self.inner
    }
}
impl StatefulInteractiveElement for Div {}

macro_rules! listeners {
    ($($name:ident: $event:ty => $list:ident;)*) => {$(
        fn $name(mut self, f: impl Fn(&$event, &mut Window, &mut App) + 'static) -> Self {
            self.interactivity().on.$list.push(Rc::new(f));
            self
        }
    )*};
}
pub trait InteractiveElement: Sized {
    fn interactivity(&mut self) -> &mut Interactivity;

    fn id(mut self, id: impl Into<ElementId>) -> Self {
        self.interactivity().id = Some(id.into());
        self
    }
    fn track_focus(mut self, focus: &FocusHandle) -> Self {
        self.interactivity().focus = Some(focus.clone());
        self
    }
    fn focusable(mut self) -> Self {
        self.interactivity().focusable = true;
        self
    }
    fn tab_stop(mut self, on: bool) -> Self {
        self.interactivity().tab_stop = Some(on);
        self
    }
    fn tab_index(mut self, index: isize) -> Self {
        self.interactivity().tab_index = Some(index);
        self
    }
    fn key_context(mut self, context: impl Into<KeyContext>) -> Self {
        self.interactivity().context = Some(context.into());
        self
    }
    fn hover(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self {
        self.interactivity().hover = Some(Box::new(f(StyleRefinement::default())));
        self
    }
    fn active(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self {
        self.interactivity().active = Some(Box::new(f(StyleRefinement::default())));
        self
    }
    fn focus_visible(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self {
        self.interactivity().focus_visible = Some(Box::new(f(StyleRefinement::default())));
        self
    }
    /// Rune styles from the nearest group around, so the name only marks that this is one.
    fn group(mut self, _name: impl Into<SharedString>) -> Self {
        self.interactivity().group = true;
        self
    }
    fn group_hover(
        mut self,
        _name: impl Into<SharedString>,
        f: impl FnOnce(StyleRefinement) -> StyleRefinement,
    ) -> Self {
        self.interactivity().group_hover = Some(Box::new(f(StyleRefinement::default())));
        self
    }
    fn occlude(mut self) -> Self {
        self.interactivity().occlude = true;
        self
    }

    listeners! {
        capture_key_down: KeyDownEvent => capture_key_down;
        on_key_down: KeyDownEvent => key_down;
        on_key_up: KeyUpEvent => key_up;
        on_modifiers_changed: ModifiersChangedEvent => modifiers;
        on_mouse_move: MouseMoveEvent => mouse_move;
        on_mouse_exit: MouseExitEvent => mouse_exit;
        on_scroll: ScrollEvent => scroll;
        on_pinch: PinchEvent => pinch;
    }
    fn on_mouse_down(
        mut self,
        button: MouseButton,
        f: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity()
            .on
            .mouse_down
            .push((Some(button), Rc::new(f)));
        self
    }
    fn on_any_mouse_down(
        mut self,
        f: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on.mouse_down.push((None, Rc::new(f)));
        self
    }
    fn on_mouse_up(
        mut self,
        button: MouseButton,
        f: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity()
            .on
            .mouse_up
            .push((Some(button), Rc::new(f)));
        self
    }
    fn on_action<A: Action>(mut self, f: impl Fn(&A, &mut Window, &mut App) + 'static) -> Self {
        self.interactivity().on.actions.push((
            TypeId::of::<A>(),
            Rc::new(move |action: &dyn Any, window: &mut Window, cx: &mut App| {
                if let Some(action) = action.downcast_ref() {
                    f(action, window, cx);
                }
            }),
        ));
        self
    }
    fn drag_over<T: 'static>(
        mut self,
        f: impl Fn(StyleRefinement, &T, &mut Window, &mut App) -> StyleRefinement + 'static,
    ) -> Self {
        self.interactivity().drag_over.push((
            TypeId::of::<T>(),
            Box::new(move |style, value, window, cx| match value.downcast_ref() {
                Some(value) => f(style, value, window, cx),
                None => style,
            }),
        ));
        self
    }
    fn on_drop<T: 'static>(mut self, f: impl Fn(&T, &mut Window, &mut App) + 'static) -> Self {
        self.interactivity().on.drop.push((
            TypeId::of::<T>(),
            Rc::new(move |value: &dyn Any, window: &mut Window, cx: &mut App| {
                if let Some(value) = value.downcast_ref() {
                    f(value, window, cx);
                }
            }),
        ));
        self
    }
    fn role(mut self, role: accesskit::Role) -> Self {
        self.interactivity().role = Some(role);
        self
    }
    fn aria_label(mut self, label: impl Into<SharedString>) -> Self {
        self.interactivity().label = Some(label.into());
        self
    }
    /// Whether a switch is on or a box ticked.
    fn aria_toggled(mut self, on: bool) -> Self {
        self.interactivity().toggled = Some(on);
        self
    }
    /// What a screen reader's press does. Rune offers elements no other action.
    fn on_a11y_action(
        mut self,
        action: accesskit::Action,
        f: impl FnMut(Option<&accesskit::ActionData>, &mut Window, &mut App) + 'static,
    ) -> Self {
        if action == accesskit::Action::Click {
            self.interactivity().a11y_click = Some(RefCell::new(Box::new(f)));
        }
        self
    }
    /// Nodes for assistive technology only, such as a web page's.
    fn a11y_synthetic_children(
        mut self,
        f: impl FnOnce(&mut A11ySubtreeBuilder) + 'static,
    ) -> Self {
        self.interactivity().subtree = Some(Box::new(f));
        self
    }
}
pub trait StatefulInteractiveElement: InteractiveElement {
    listeners! {
        on_click: ClickEvent => click;
        on_hover: bool => hover;
    }
    fn tooltip(mut self, f: impl Fn(&mut Window, &mut App) -> AnyView + 'static) -> Self {
        self.interactivity().tooltip = Some(Rc::new(f));
        self
    }
    fn overflow_scroll(mut self) -> Self {
        let style = &mut self.interactivity().style;
        style.overflow_x = Some(Overflow::Scroll);
        style.overflow_y = Some(Overflow::Scroll);
        self
    }
    fn overflow_x_scroll(mut self) -> Self {
        self.interactivity().style.overflow_x = Some(Overflow::Scroll);
        self
    }
    fn overflow_y_scroll(mut self) -> Self {
        self.interactivity().style.overflow_y = Some(Overflow::Scroll);
        self
    }
    fn track_scroll(mut self, handle: &ScrollHandle) -> Self {
        self.interactivity().scroll = Some(handle.clone());
        self
    }
    fn on_drag<T: 'static, W: Render>(
        mut self,
        value: T,
        ghost: impl Fn(&T, Point<Pixels>, &mut Window, &mut App) -> Entity<W> + 'static,
    ) -> Self {
        let value = Rc::new(value);
        let dragged = value.clone();
        self.interactivity().drag = Some(DragSource {
            value,
            view: Rc::new(move |window, cx| ghost(&dragged, Point::default(), window, cx).into()),
            files: None,
        });
        self
    }
    /// What another app receives when the drag leaves this one. Goes after [`Self::on_drag`].
    fn external_drag_payload<T: 'static>(
        mut self,
        f: impl Fn(&T, &mut Window, &mut App) -> Option<ExternalDragPayload> + 'static,
    ) -> Self {
        if let Some(drag) = &mut self.interactivity().drag {
            let value = drag.value.clone();
            drag.files = Some(Rc::new(move |window, cx| {
                f(value.downcast_ref()?, window, cx)
            }));
        }
        self
    }
}

fn hidden() -> El {
    el().absolute(0.0, 0.0).size(0.0, 0.0)
}

/// Sizes, placement and the way a parent lays `e` out.
fn size_el(mut e: El, s: &StyleRefinement, cx: &Lower) -> El {
    macro_rules! length {
        ($value:expr, $points:ident, $part:ident) => {
            match $value {
                Some(Length::Px(v)) => e = e.$points(v),
                Some(Length::Fraction(v)) => e = e.$part(v),
                Some(Length::Auto) | None => {}
            }
        };
    }
    length!(s.width, w, w_frac);
    length!(s.height, h, h_frac);
    length!(s.max_width, max_w, max_w_frac);
    length!(s.max_height, max_h, max_h_frac);
    // As in CSS, something that clips may be smaller than what is in it.
    let floor = |v: Option<Length>, o: Option<Overflow>| v.or(o.map(|_| Length::Px(0.0)));
    length!(floor(s.min_width, s.overflow_x), min_w, min_w_frac);
    length!(floor(s.min_height, s.overflow_y), min_h, min_h_frac);

    let [top, right, bottom, left] = s.inset;
    if s.absolute == Some(true) {
        let points = |v: Option<Length>| v.and_then(Length::points);
        let part = |v: Option<Length>| match v {
            Some(Length::Fraction(v)) => Some(v),
            _ => None,
        };
        let parts = [left, top, right, bottom].map(part);
        e = if parts.iter().any(Option::is_some) {
            // Rune takes all four insets as fractions or none; zero is the same either way.
            let zero = |i: usize, v| parts[i].or(points(v).filter(|v| *v == 0.0));
            e.pin_frac(zero(0, left), zero(1, top), zero(2, right), zero(3, bottom))
        } else {
            e.pin(points(left), points(top), points(right), points(bottom))
        };
    } else {
        if s.inset.iter().any(Option::is_some) {
            let points = |a: Option<Length>, b: Option<Length>| {
                let v = |v: Option<Length>| v.and_then(Length::points);
                v(a).or(v(b).map(|v| -v)).unwrap_or(0.0)
            };
            e = e.offset(points(left, right), points(top, bottom));
        }
        if cx.flex {
            let grow = s.grow.unwrap_or(0.0);
            // `grow` starts Rune's item from nothing, as `flex: 1` does. Without a basis the
            // content's size is the start.
            match s.basis {
                Some(Length::Px(v)) if v == 0.0 || grow == 0.0 => {
                    e = if grow > 0.0 {
                        e.grow(grow)
                    } else {
                        e.flex_basis(v)
                    };
                }
                Some(Length::Px(v)) => e = e.grow(grow).flex_basis(v),
                Some(Length::Fraction(v)) => {
                    if grow > 0.0 {
                        e = e.grow(grow);
                    }
                    e = e.flex_basis_frac(v);
                }
                _ if grow > 0.0 => e = e.grow(grow),
                _ => {}
            }
            // Text in GPUI is never narrower than on one line, so neither is what is sized by it.
            let by_content = !cx.column
                && [s.width, s.min_width, s.basis].iter().all(Option::is_none)
                && s.overflow_x.is_none()
                && grow == 0.0;
            e = e.shrink_by(s.shrink.unwrap_or(if by_content { 0.0 } else { 1.0 }));
            if let Some(align) = s.align_self {
                e = match align {
                    AlignItems::Start => e.self_start(),
                    AlignItems::End => e.self_end(),
                    AlignItems::Center => e.self_center(),
                    AlignItems::Baseline => e.self_baseline(),
                    AlignItems::Stretch => e.self_stretch(),
                };
            }
        }
    }
    let [mt, mr, mb, ml] = s.margin;
    let auto = |v| v == Some(Length::Auto);
    // Auto margins only have a counterpart across a column, the one place the shell uses them.
    if cx.column && (auto(ml) || auto(mr)) {
        e = match (auto(ml), auto(mr)) {
            (true, true) => e.self_center(),
            (true, false) => e.self_end(),
            _ => e.self_start(),
        };
    }
    for (value, set) in [
        (mt, El::mt as fn(El, f32) -> El),
        (mr, El::mr),
        (mb, El::mb),
        (ml, El::ml),
    ] {
        if let Some(Length::Px(v)) = value.filter(|v| *v != Length::Px(0.0)) {
            e = set(e, v);
        }
    }
    e
}

/// Rounds `e` and lights it from above.
fn shadows(mut e: El, s: &StyleRefinement) -> El {
    let radius = s.radius.map(|r| r.unwrap_or(0.0));
    if radius.iter().any(|r| *r > 0.0) {
        e = if radius.iter().all(|r| *r == radius[0]) {
            e.radius(radius[0])
        } else {
            e.corners(radius)
        };
    }
    for shadow in s.shadow.iter().flatten() {
        e = e.box_shadow(Shadow {
            x: shadow.offset.x.0,
            y: shadow.offset.y.0,
            blur: shadow.blur_radius.0,
            spread: shadow.spread_radius.0,
            color: rune_color(shadow.color),
            inset: shadow.inset,
        });
    }
    if look::installed().is_some() && floats(s) {
        // A wide shadow alone leaves a card hovering; a tight one shows where its edge is.
        e = e
            .box_shadow(shadow(1.0, 4.0, 0.0, rune::Color::BLACK.alpha(0.28)))
            .continuous_corners();
    }
    e
}
/// Whether this lies above what is around it.
fn floats(s: &StyleRefinement) -> bool {
    s.shadow.iter().flatten().any(|s| !s.inset)
}
fn shadow(y: f32, blur: f32, spread: f32, color: rune::Color) -> Shadow {
    Shadow {
        x: 0.0,
        y,
        blur,
        spread,
        color,
        inset: false,
    }
}
/// Everything about how `e` itself looks, with its edge `lit` from above or not.
fn paint_el(mut e: El, s: &StyleRefinement, lit: bool) -> El {
    for (value, set) in s
        .padding
        .iter()
        .zip([El::pt as fn(El, f32) -> El, El::pr, El::pb, El::pl])
    {
        if let Some(Length::Px(v)) = value {
            e = set(e, *v);
        }
    }
    if let Some(Background(color)) = s.bg.filter(|b| b.0.a > 0.0) {
        e = e.fill(rune_color(color));
    }
    let widths = s.border.map(|w| w.unwrap_or(0.0));
    if widths.iter().any(|w| *w > 0.0) {
        let border = s.border_color.unwrap_or_default();
        let color = rune_color(border);
        let even = widths.iter().all(|w| *w == widths[0]);
        e = if even && lit {
            e.border_gradient(widths[0], rune_color(border.alpha(border.a * 1.8)), color)
        } else if even {
            e.border(widths[0], color)
        } else {
            e.border_sides(widths, color)
        }
        .border_layout();
        if s.border_dashed {
            e = e.border_dash(4.0, 3.0);
        }
    }
    e = shadows(e, s);
    if let Some(opacity) = s.opacity {
        e = e.opacity(opacity);
    }
    if s.invisible == Some(true) {
        e = e.opacity(0.0);
    }
    if let Some(cursor) = s.cursor {
        e = e.cursor(cursor.rune());
    }
    e
}

impl Element for Div {
    fn lower(self: Box<Self>, cx: &mut Lower) -> El {
        let Self { inner, children } = *self;
        inner.lower(children, cx)
    }
    fn name(&self) -> Option<u64> {
        self.inner.id.as_ref().map(|id| join(2, id))
    }
}
impl Interactivity {
    fn lower(mut self, mut children: Vec<AnyElement>, cx: &mut Lower) -> El {
        if self.style.hidden {
            return hidden();
        }
        let still = std::mem::take(&mut cx.still);
        let (outer_scope, outer_node) = (cx.scope, cx.node);
        let look = look::installed();
        let identity = look
            .zip(self.drag.as_ref())
            .and_then(|(look, drag)| (look.identity)(&*drag.value));
        let key = match (&identity, &self.id) {
            (Some(identity), _) => join(outer_scope, identity),
            (None, Some(id)) => join(outer_scope, id),
            (None, None) => cx.place,
        };
        if self.id.is_some() {
            cx.scope = key;
        }
        let window = cx.window.id();

        if self.focus.is_none()
            && (self.focusable || self.tab_index.is_some() || self.tab_stop == Some(true))
        {
            self.focus = Some(cx.window.own_focus(key));
        }
        if let Some(focus) = &self.focus
            && let Some(style) = &self.focus_visible
            && cx.window.shows_focus(focus)
        {
            self.style.refine(style);
        }
        if let Some((over, drag)) = cx.window.drag_over.zip(cx.app.drag.as_ref())
            && over == key
        {
            let value = drag.value.clone();
            for (kind, f) in &self.drag_over {
                if (*value).type_id() == *kind {
                    let style = f(StyleRefinement::default(), &*value, cx.window, cx.app);
                    self.style.refine(&style);
                }
            }
        }

        let mut style = std::mem::take(&mut self.style);
        let (mut option_of, mut framed) = (None, None);
        if let Some(look) = look {
            let mut part = look::Part {
                id: self.id.as_ref(),
                role: self.role,
                toggled: self.toggled,
                label: &mut self.label,
                style: &mut style,
                hover: self.hover.as_deref_mut(),
                children: &mut children,
                option_of: None,
                framed: None,
            };
            (look.restyle)(&mut part, cx.app);
            (option_of, framed) = (part.option_of, part.framed);
        }
        let clips = [style.overflow_x, style.overflow_y].map(|o| o == Some(Overflow::Hidden));
        let hint =
            look.and_then(|l| l.hint(self.id.as_ref(), &style, self.occlude, identity.is_some()));
        let page = look.zip(framed).filter(|_| !cx.window.is_fullscreen());
        // Rune's rounded clip takes the element's own shadow with it, so that goes on a box around.
        let mut frame = None;
        // What floats catches the light on its upper edge.
        let lit = look.is_some() && floats(&style);
        if let Some((look, chrome)) = page {
            let edge = rune_color(cx.text.color);
            // On a light frame the same shadow looks dirty.
            let depth = if chrome.l > 0.5 { 0.09 } else { 0.22 };
            let card = rune::col()
                .items_stretch()
                .grow(1.0)
                .min_w(0.0)
                .min_h(0.0)
                .radius(look.page_radius)
                .box_shadow(shadow(0.0, 0.0, 1.0, edge.alpha(0.1)))
                .box_shadow(shadow(3.0, 14.0, 0.0, rune::Color::BLACK.alpha(depth)));
            let around = size_el(rune::col().items_stretch(), &style, cx).fill(rune_color(chrome));
            frame = Some((around, Some(card)));
            style.radius = [Some(look.page_radius); 4];
        }
        if clips == [true, true] && style.shadow.as_ref().is_some_and(|s| !s.is_empty()) {
            let around = rune::col().items_stretch();
            frame = Some((shadows(size_el(around, &style, cx), &style), None));
            style.shadow = None;
        }
        // The chosen option's highlight is on its own, to move to the next one.
        let mut highlight = None;
        if let Some(of) = &option_of
            && let Some(Background(color)) = style.bg.take()
        {
            let radius = style.radius[0].unwrap_or(0.0);
            highlight = Some(look::highlight(of, color, radius));
        }
        let flex = style.flex == Some(true);
        let column = !flex || style.column == Some(true);
        let mut e = if column { rune::col() } else { row() };
        e = if frame.is_some() {
            e.w_frac(1.0).h_frac(1.0).min_h(0.0).shrink_by(1.0)
        } else {
            size_el(e, &style, cx)
        };
        e = paint_el(e, &style, lit);
        if flex {
            e = match style.align {
                Some(AlignItems::Start) => e.items_start(),
                Some(AlignItems::End) => e.items_end(),
                Some(AlignItems::Center) => e.items_center(),
                Some(AlignItems::Baseline) => e.items_baseline(),
                Some(AlignItems::Stretch) | None => e.items_stretch(),
            };
            e = match style.justify {
                Some(JustifyContent::End) => e.justify_end(),
                Some(JustifyContent::Center) => e.justify_center(),
                Some(JustifyContent::Between) => e.justify_between(),
                Some(JustifyContent::Around) => e.justify_around(),
                Some(JustifyContent::Start) | None => e,
            };
            let gap = |v: Option<Length>| v.and_then(Length::points).unwrap_or(0.0);
            let (x, y) = (gap(style.gap_x), gap(style.gap_y));
            if x != 0.0 || y != 0.0 {
                e = e.gaps(y, x);
            }
            if style.wrap {
                e = e.flex_wrap();
            }
        } else {
            e = e.items_stretch();
        }

        let scrolls = [style.overflow_x, style.overflow_y].map(|o| o == Some(Overflow::Scroll));
        let radius = style
            .radius
            .iter()
            .flatten()
            .fold(0.0_f32, |a, b| a.max(*b));
        if clips == [true, true] {
            e = e.clip_rounded(radius);
        } else {
            if clips[0] {
                e = e.clip_x();
            }
            if clips[1] {
                e = e.clip_y();
            }
        }

        // Hover, pressed and group looks live in Rune, so they change without a rebuild.
        let mut text_style = cx.text.refined(&style.text);
        let mut group = self.group;
        if let Some(hover) = &self.hover {
            if look.is_some() {
                e = e.hover_motion(look::HOVER.0, look::HOVER.1);
            }
            if let Some(Background(color)) = hover.bg {
                e = e.hover_fill(rune_color(color));
            }
            if let Some(color) = hover.border_color {
                e = e.hover_border(rune_color(color));
            }
            if let Some(color) = hover.text.color {
                text_style.group_color = Some(color);
                group = true;
            }
        }
        if look.is_some() && self.role == Some(accesskit::Role::Button) {
            // Icon buttons give a little. A wide row that shrinks would only look unsteady.
            let small = |v| matches!(v, Some(Length::Px(v)) if v <= 32.0);
            if small(style.width) && small(style.height) {
                e = e.press_scale(0.9);
            }
        }
        if let Some(Background(color)) = self.active.as_ref().and_then(|a| a.bg) {
            e = e.press_fill(rune_color(color));
        }
        if let Some(opacity) = self.group_hover.as_ref().and_then(|s| s.opacity) {
            // Rune multiplies the element's own opacity by the group's.
            let rest = style.opacity.unwrap_or(1.0);
            e = e.opacity(1.0).group_opacity(rest, opacity);
        }
        if group {
            e = e.hover_group_pointer();
        }

        let name = key_name(key);
        let on = Rc::new(std::mem::take(&mut self.on));
        let tooltip = self.tooltip.take();
        let scroll_view = scrolls != [false, false];
        let pointer = on.pointer() || self.focus.is_some() || self.occlude;
        let has_node = pointer
            || !(on.actions.is_empty()
                && on.capture_key_down.is_empty()
                && on.key_down.is_empty()
                && on.key_up.is_empty()
                && on.modifiers.is_empty()
                && on.mouse_move.is_empty()
                && on.mouse_exit.is_empty()
                && on.scroll.is_empty()
                && on.pinch.is_empty()
                && on.hover.is_empty()
                && on.drop.is_empty())
            || self.context.is_some()
            || self.drag.is_some();
        if has_node {
            let stop = self
                .tab_stop
                .or(self.focus.as_ref().and_then(|f| f.tab_stop))
                .unwrap_or(self.focusable || self.tab_index.is_some());
            let tab = self
                .tab_index
                .or(self.focus.as_ref().map(|f| f.tab_index))
                .unwrap_or(0);
            let node = cx.push_node(Node {
                parent: Some(outer_node),
                focus: self.focus.clone(),
                tab: (stop && tab >= 0).then_some(tab),
                context: self.context.clone(),
                on: on.clone(),
                occlude: self.occlude,
                text_field: false,
                bounds: Cell::default(),
            });
            cx.node = node;
            if cx.window.drag_over == Some(key) && cx.app.drag_target.is_some() {
                // The same place, in the frame being drawn.
                cx.app.drag_target = Some((window, node));
            }
            e = listen(e, window, node, key, &on, &self, pointer, scroll_view);
            if self.focus.is_some() && !on.click.is_empty() {
                let node = cx.window.next_nodes.nodes.borrow()[node].clone();
                e = e.on_layout_any(move |rect, tx| {
                    node.bounds.set(Bounds::from_rect(rect));
                    tx.live_only();
                });
            }
        }
        if !on.hover.is_empty() || tooltip.is_some() {
            let (node, anchor) = (cx.node, name.clone());
            let heard = !on.hover.is_empty();
            e = e.on_hover_change(move |h: &mut Host, inside, tx| {
                h.event(window, tx, |window, cx| {
                    if heard {
                        window.hover(node, inside, cx);
                    }
                    if let Some(tooltip) = &tooltip {
                        window.tooltip_hover(&anchor, tooltip, inside, cx);
                    }
                });
            });
        }
        if self.occlude {
            e = e.hit();
        }

        e = crate::a11y::describe(e, self.role, self.label.as_ref(), !on.click.is_empty());
        if let Some(on) = self.toggled {
            e = e.checked(on);
        }
        if cx.window.a11y {
            let listener = self.a11y_click.take();
            let mut actions = Vec::new();
            if !on.click.is_empty() || listener.is_some() {
                actions.push(rune::a11y::Action::Click);
            }
            if self.focus.is_some() {
                actions.push(rune::a11y::Action::Focus);
            }
            if !actions.is_empty() {
                e = e.a11y_actions(&actions);
                let frame = &cx.window.next_nodes;
                frame
                    .a11y
                    .borrow_mut()
                    .insert(name.clone(), (cx.node, listener));
            }
            let focused = self.focus.as_ref().is_some_and(|f| f.is_focused(cx.window));
            if let Some(subtree) = self.subtree.take() {
                e = crate::a11y::subtree(e, window, focused, subtree);
            } else if focused {
                e = e.a11y_focused();
            }
        }

        // Children.
        let outer_text = std::mem::replace(&mut cx.text, text_style);
        let outer_box = (cx.flex, cx.column);
        (cx.flex, cx.column) = (flex, column);
        let place = cx.place;
        // What has no name is told apart by its place among the others that don't.
        let named: Vec<Option<u64>> = children.iter().map(|c| c.0.name()).collect();
        let mixed = named.iter().any(Option::is_some) && named.contains(&None)
            || cx.window.mixed.contains(&place);
        if mixed {
            cx.window.mixed.insert(place);
        }
        let pushed = cx.window.pushed.contains(&place);
        let mut unnamed = 0;
        let mut hints = Vec::with_capacity(children.len());
        let mut lowered: Vec<El> = children
            .into_iter()
            .zip(named)
            .map(|(child, named)| {
                cx.still = pushed;
                let mut e = cx.child(unnamed, child);
                cx.still = false;
                if mixed && e.key_ref().is_none() {
                    e = e.key(key_name(join(place, named.ok_or(unnamed))));
                }
                unnamed += usize::from(named.is_none());
                hints.push(cx.hint.take());
                e
            })
            .collect();
        if look.is_some() {
            let slides =
                |h: &Option<Hint>| matches!(h, Some(Hint::Entrance(look::Entrance::Slide(_))));
            if hints.iter().any(slides) {
                cx.window.pushed.insert(place);
            }
            let rows = hints.contains(&Some(Hint::Row));
            let contained = still || matches!(hint, Some(Hint::Float { .. } | Hint::Row));
            for (e, hint) in lowered.iter_mut().zip(hints) {
                let child = std::mem::replace(e, el());
                *e = match hint {
                    Some(hint) => look::moving(child, hint),
                    None if rows => look::row(child),
                    None if pushed => look::pushed(child),
                    None if contained => look::still(child),
                    None => child,
                };
            }
        }
        cx.hint = hint;
        (cx.flex, cx.column) = outer_box;
        cx.text = outer_text;

        if scroll_view {
            if look.is_some() {
                e = e.mount_whole();
                if self.role != Some(accesskit::Role::TextInput) {
                    e = e.scroll_edge_fade(18.0);
                }
            }
            e = match scrolls {
                [true, true] => e.scroll_xy(),
                [true, false] => e.scroll_x(),
                _ => e.scroll(Default::default()),
            };
            let handle = self.scroll.take().unwrap_or_default();
            handle.lay_out(window, &name, &mut lowered);
            let node = (!on.scroll.is_empty()).then_some(cx.node);
            e = e
                .on_layout_any({
                    let state = handle.0.clone();
                    move |rect, tx| {
                        state.bounds.set(Bounds::from_rect(rect));
                        tx.live_only();
                    }
                })
                .on_scroll_offset({
                    let state = handle.0.clone();
                    move |at| {
                        // A move not yet applied is where the handle already says it is.
                        if state.pending.borrow().is_none() {
                            state
                                .offset
                                .set(point(px(-at.offset[0]), px(-at.offset[1])));
                        }
                        state.max.set(point(px(at.max[0]), px(at.max[1])));
                    }
                });
            if let Some(node) = node {
                e = e.on_scroll_offset_state(move |h: &mut Host, _, tx| {
                    h.event(window, tx, |window, cx| window.scrolled(node, cx));
                });
            }
        }
        if style.reverse {
            lowered.reverse();
        }
        (cx.scope, cx.node) = (outer_scope, outer_node);
        if self.id.is_some() || self.focus.is_some() || scroll_view {
            e = e.key(name.clone());
        }
        if highlight.is_some() {
            // It passes behind the other options.
            e = e.paint_order(-1);
        }
        e = e.children(highlight).children(lowered);
        match frame {
            None => e,
            // What moves is the box around, so that has to be told from its siblings too.
            Some((around, None)) => {
                let around = around.child(look::still(e));
                if look.is_some() {
                    around.key(format!("{name}-around"))
                } else {
                    around
                }
            }
            Some((around, Some(card))) => {
                let inset = look.map_or(0.0, |l| l.page_inset);
                around.pr(inset).pb(inset).pl(inset).child(card.child(e))
            }
        }
    }
}

/// Sends what the pointer does over `e` to its node.
fn listen(
    mut e: El,
    window: WindowId,
    node: usize,
    key: ElementKey,
    on: &Listeners,
    from: &Interactivity,
    pointer: bool,
    scroll_view: bool,
) -> El {
    if let Some(drag) = &from.drag {
        e = host::drag_source(e, window, node, drag.clone());
    } else if pointer {
        e = host::pointer(e, window, node);
    }
    if !on.mouse_move.is_empty() {
        e = e.on_pointer_move_local(move |h: &mut Host, p, tx| {
            h.event(window, tx, |window, cx| {
                window.moved_over(node, point(px(p.window_x), px(p.window_y)), cx);
            });
        });
    }
    if !on.scroll.is_empty() && !scroll_view {
        e = host::wheel(e, window, node);
    }
    if !on.pinch.is_empty() {
        e = host::magnify(e, window, node);
    }
    if !from.drag_over.is_empty() || !on.drop.is_empty() {
        let kinds: Rc<[TypeId]> = from
            .drag_over
            .iter()
            .map(|d| d.0)
            .chain(on.drop.iter().map(|d| d.0))
            .collect();
        e = host::drop_target(e, window, node, key, kinds);
    }
    e
}

// --- Scrolling ---

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ScrollMove {
    To(Point<Pixels>),
    Reveal(usize),
    Top(usize),
}
#[derive(Default)]
pub(crate) struct ScrollState {
    /// As GPUI has it: negative once scrolled.
    pub offset: Cell<Point<Pixels>>,
    pub max: Cell<Point<Pixels>>,
    pub bounds: Cell<Bounds<Pixels>>,
    pub pending: RefCell<Option<ScrollMove>>,
    /// The window and key it was last drawn with, and its children's keys.
    pub drawn: RefCell<Option<(WindowId, String)>>,
    pub items: RefCell<Vec<String>>,
}
thread_local! {
    /// Handles asked to move since their window last looked.
    static MOVED: RefCell<Vec<std::rc::Weak<ScrollState>>> = const { RefCell::new(Vec::new()) };
}
#[derive(Clone, Default)]
pub struct ScrollHandle(pub(crate) Rc<ScrollState>);
impl std::fmt::Debug for ScrollHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ScrollHandle")
            .field(&self.0.offset.get())
            .finish()
    }
}
impl ScrollHandle {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn offset(&self) -> Point<Pixels> {
        self.0.offset.get()
    }
    pub fn max_offset(&self) -> Point<Pixels> {
        self.0.max.get()
    }
    pub fn bounds(&self) -> Bounds<Pixels> {
        self.0.bounds.get()
    }
    fn ask(&self, to: ScrollMove) {
        *self.0.pending.borrow_mut() = Some(to);
        MOVED.with_borrow_mut(|moved| moved.push(Rc::downgrade(&self.0)));
    }
    pub fn set_offset(&self, offset: Point<Pixels>) {
        self.0.offset.set(offset);
        self.ask(ScrollMove::To(offset));
    }
    pub fn scroll_to_item(&self, index: usize) {
        self.ask(ScrollMove::Reveal(index));
    }
    pub fn scroll_to_top_of_item(&self, index: usize) {
        self.ask(ScrollMove::Top(index));
    }
    /// Notes what this frame draws, and gives every child a key to scroll to.
    fn lay_out(&self, window: WindowId, name: &str, children: &mut [El]) {
        let mut items = self.0.items.borrow_mut();
        items.clear();
        for (i, slot) in children.iter_mut().enumerate() {
            let key = match slot.key_ref() {
                Some(key) => key.to_owned(),
                None => {
                    let key = format!("{name}-{i}");
                    *slot = std::mem::replace(slot, el()).key(key.clone());
                    key
                }
            };
            items.push(key);
        }
        *self.0.drawn.borrow_mut() = Some((window, name.to_owned()));
    }
    /// Applies what was asked of handles in `window`.
    pub(crate) fn apply_moves(window: WindowId, tx: &mut rune::Tx) {
        let moved = MOVED.with_borrow_mut(std::mem::take);
        let mut later = Vec::new();
        for weak in moved {
            let Some(state) = weak.upgrade() else {
                continue;
            };
            let drawn = state.drawn.borrow().clone();
            let Some((_, name)) = drawn.filter(|(w, _)| *w == window) else {
                // Not drawn yet, or in another window.
                later.push(weak);
                continue;
            };
            let Some(to) = state.pending.borrow_mut().take() else {
                continue;
            };
            let items = state.items.borrow();
            match to {
                ScrollMove::To(at) => tx.scroll_to_instant(name, -at.x.0, -at.y.0),
                ScrollMove::Reveal(i) => {
                    if let Some(item) = items.get(i) {
                        tx.scroll_into_view_in(name, item.clone());
                    }
                }
                ScrollMove::Top(i) => {
                    if let Some(item) = items.get(i) {
                        tx.scroll_key_to(item.clone(), 0.0);
                    }
                }
            }
        }
        MOVED.with_borrow_mut(|moved| moved.extend(later));
    }
}

// --- Text ---

/// Rune names fonts by `&'static str`; an app uses a handful.
fn family(name: &str) -> rune::Family {
    thread_local! {
        static NAMES: RefCell<HashMap<String, &'static str>> = RefCell::default();
    }
    match name {
        "" | "sans-serif" | ".SystemUIFont" => rune::Family::Sans,
        "monospace" => rune::Family::SystemMono,
        name => rune::Family::Named(NAMES.with_borrow_mut(|names| match names.get(name) {
            Some(name) => name,
            None => {
                let leaked: &'static str = Box::leak(name.to_owned().into_boxed_str());
                names.insert(name.to_owned(), leaked);
                leaked
            }
        })),
    }
}
/// `style` as Rune's font.
pub(crate) fn font(style: &TextStyle) -> rune::TextStyle {
    let size = style.font_size.0;
    let line = match style.line_height {
        Length::Px(v) => v,
        Length::Fraction(v) => (v * size).round(),
        Length::Auto => 0.0,
    };
    let mut font = rune::TextStyle::new(size, style.font_weight.0);
    font.family = family(&style.font_family);
    font.line_height = line;
    font.italic = style.font_style != FontStyle::Normal;
    font
}
fn text_el(content: SharedString, spans: Vec<Span>, cx: &Lower) -> El {
    let style = &cx.text;
    let len = content.len();
    let content = String::from(content);
    let mut e = if spans.is_empty() && !style.underline {
        text(content)
    } else {
        let mut spans = spans;
        if style.underline {
            spans.push(Span {
                underline: Some(rune_color(style.color)),
                ..Span::new(0, len)
            });
        }
        rich(content, spans)
    };
    e = e.font(font(style)).color(rune_color(style.color));
    if let Some(color) = style.group_color {
        e = e.group_color(rune_color(color));
    }
    if style.strikethrough {
        e = e.strike(0, len, None);
    }
    match style.align {
        TextAlign::Left => {}
        TextAlign::Center => e = e.align(rune::Align::Center),
        TextAlign::Right => e = e.align(rune::Align::End),
    }
    if let Some(lines) = style.line_clamp {
        e = e.wrap().max_lines(lines);
    } else if style.truncate {
        e = e.truncate();
    } else if style.nowrap {
        e = e.nowrap();
    } else {
        e = e.wrap_anywhere();
    }
    if cx.flex {
        // GPUI measures a line at its full width before anything shrinks it.
        e = e.shrink();
        if style.truncate || style.line_clamp.is_some() {
            e = e.min_w(0.0);
        }
    }
    e
}
impl Element for SharedString {
    fn lower(self: Box<Self>, cx: &mut Lower) -> El {
        text_el(*self, Vec::new(), cx)
    }
}

/// Text with styles over parts of it.
pub struct StyledText {
    text: SharedString,
    spans: Vec<Span>,
    strikes: Vec<Range<usize>>,
}
impl StyledText {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            spans: Vec::new(),
            strikes: Vec::new(),
        }
    }
    pub fn with_highlights(
        mut self,
        highlights: impl IntoIterator<Item = (Range<usize>, HighlightStyle)>,
    ) -> Self {
        for (range, style) in highlights {
            if style.strikethrough.is_some() {
                self.strikes.push(range.clone());
            }
            let mut span = Span::new(range.start, range.end);
            span.weight = style.font_weight.map(|w| w.0);
            span.color = style.color.map(rune_color);
            span.bg = style.background_color.map(rune_color);
            span.italic = style.font_style.is_some_and(|s| s != FontStyle::Normal);
            span.underline = style
                .underline
                .map(|u| u.color.or(style.color))
                .map(|c| c.map_or(rune::Color::TRANSPARENT, rune_color));
            self.spans.push(span);
        }
        self
    }
    /// Rune spans switch between the text's family and the monospace one.
    pub fn with_font_family_overrides(
        mut self,
        families: impl IntoIterator<Item = (Range<usize>, SharedString)>,
    ) -> Self {
        for (range, _) in families {
            self.spans.push(Span {
                mono: true,
                ..Span::new(range.start, range.end)
            });
        }
        self
    }
    fn into_el(mut self, cx: &Lower) -> El {
        for span in &mut self.spans {
            // An underline without a colour takes its text's.
            if span.underline == Some(rune::Color::TRANSPARENT) {
                span.underline = Some(rune_color(cx.text.color));
            }
        }
        let mut e = text_el(self.text, self.spans, cx);
        for range in self.strikes {
            e = e.strike(range.start, range.end, None);
        }
        e
    }
}
impl Element for StyledText {
    fn lower(self: Box<Self>, cx: &mut Lower) -> El {
        self.into_el(cx)
    }
}
/// [`StyledText`] with parts that can be clicked.
#[allow(clippy::type_complexity)]
pub struct InteractiveText {
    text: StyledText,
    links: Option<(Vec<Range<usize>>, Rc<dyn Fn(usize, &mut Window, &mut App)>)>,
}
impl InteractiveText {
    pub fn new(_id: impl Into<ElementId>, text: StyledText) -> Self {
        Self { text, links: None }
    }
    pub fn on_click(
        mut self,
        ranges: Vec<Range<usize>>,
        f: impl Fn(usize, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.links = Some((ranges, Rc::new(f)));
        self
    }
}
impl Element for InteractiveText {
    fn lower(self: Box<Self>, cx: &mut Lower) -> El {
        let mut e = self.text.into_el(cx);
        if let Some((ranges, f)) = self.links {
            for (i, range) in ranges.into_iter().enumerate() {
                e = e.link(rune::Link::new(range, i.to_string()));
            }
            let window = cx.window.id();
            e = e.on_link(move |h: &mut Host, id: &str, tx: &mut rune::Tx| {
                if let Ok(i) = id.parse() {
                    h.event(window, tx, |window, cx| f(i, window, cx));
                }
            });
        }
        e
    }
}

// --- Pictures ---

#[derive(Default)]
pub struct Svg {
    style: StyleRefinement,
    path: SharedString,
}
pub fn svg() -> Svg {
    Svg::default()
}
impl Svg {
    pub fn path(mut self, path: impl Into<SharedString>) -> Self {
        self.path = path.into();
        self
    }
}
impl Styled for Svg {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}
impl Element for Svg {
    fn lower(self: Box<Self>, cx: &mut Lower) -> El {
        let size = [self.style.width, self.style.height]
            .into_iter()
            .flatten()
            .find_map(Length::points)
            .unwrap_or(16.0);
        let Some(glyph) = cx.app.icon(&self.path) else {
            return size_el(el(), &self.style, cx);
        };
        let style = cx.text.refined(&self.style.text);
        let mut e = icon(glyph, size).color(rune_color(style.color));
        if let Some(color) = style.group_color {
            e = e.group_color(rune_color(color));
        }
        paint_el(size_el(e, &self.style, cx), &self.style, false)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ObjectFit {
    #[default]
    Contain,
    Cover,
    Fill,
}
#[derive(Clone)]
pub enum ImageSource {
    Image(Arc<Image>),
    Render(Arc<RenderImage>),
}
impl From<Arc<Image>> for ImageSource {
    fn from(image: Arc<Image>) -> Self {
        Self::Image(image)
    }
}
impl From<Arc<RenderImage>> for ImageSource {
    fn from(image: Arc<RenderImage>) -> Self {
        Self::Render(image)
    }
}
pub struct Img {
    style: StyleRefinement,
    source: ImageSource,
    fit: ObjectFit,
}
pub fn img(source: impl Into<ImageSource>) -> Img {
    Img {
        style: StyleRefinement::default(),
        source: source.into(),
        fit: ObjectFit::default(),
    }
}
impl Img {
    pub fn object_fit(mut self, fit: ObjectFit) -> Self {
        self.fit = fit;
        self
    }
}
impl Styled for Img {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}
impl Element for Img {
    fn lower(self: Box<Self>, cx: &mut Lower) -> El {
        if let ImageSource::Render(image) = &self.source
            && let Some(size) = crate::surfaces::size(image.id)
        {
            return live(image.clone(), size, self.fit, self.style).lower(cx);
        }
        let mut e = paint_el(size_el(el(), &self.style, cx), &self.style, false);
        let fit = match self.fit {
            ObjectFit::Contain => SurfaceFit::Fit,
            ObjectFit::Cover => SurfaceFit::Fill,
            ObjectFit::Fill => SurfaceFit::Stretch,
        };
        if let Some(picture) = cx.app.images.get(&self.source) {
            if self.style.width.is_none() && self.style.height.is_none() {
                e = e.size(picture.size[0], picture.size[1]);
            }
            e = match &picture.look {
                Look::Pixels(pixels) => e.pixels_fit(pixels, fit),
                Look::Vector(glyph) => {
                    let side = self
                        .style
                        .width
                        .and_then(Length::points)
                        .unwrap_or(picture.size[0]);
                    e.child(icon(glyph.clone(), side))
                }
            };
        }
        e
    }
}
/// A picture that is on the GPU, such as a page's last frame.
fn live(
    image: Arc<RenderImage>,
    [w, h]: [f32; 2],
    fit: ObjectFit,
    style: StyleRefinement,
) -> Box<Canvas> {
    let mut canvas = canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let (x, y) = (bounds.size.width.0 / w, bounds.size.height.0 / h);
            let (x, y) = match fit {
                ObjectFit::Contain => (x.min(y), x.min(y)),
                ObjectFit::Cover => (x.max(y), x.max(y)),
                ObjectFit::Fill => (x, y),
            };
            let drawn = size(px(w * x), px(h * y));
            let origin = point(
                bounds.origin.x + (bounds.size.width - drawn.width) / 2.0,
                bounds.origin.y + (bounds.size.height - drawn.height) / 2.0,
            );
            let drawn = Bounds {
                origin,
                size: drawn,
            };
            let _ = window.paint_image(bounds, drawn, Default::default(), image, 0, false);
        },
    );
    canvas.style = style;
    Box::new(canvas)
}
enum Look {
    Pixels(rune::Pixels),
    Vector(rune::OwnedIcon),
}
struct Picture {
    size: [f32; 2],
    look: Look,
}
enum Source {
    Image(Weak<Image>),
    Render(Weak<RenderImage>),
}
impl Source {
    fn alive(&self) -> bool {
        match self {
            Self::Image(image) => image.strong_count() > 0,
            Self::Render(image) => image.strong_count() > 0,
        }
    }
}
/// Decoded pictures, kept for as long as the app holds on to their sources.
#[derive(Default)]
pub(crate) struct Images {
    by_source: HashMap<usize, (Source, Option<Picture>)>,
}
impl Images {
    fn get(&mut self, source: &ImageSource) -> Option<&Picture> {
        let address = match source {
            ImageSource::Image(image) => Arc::as_ptr(image) as usize,
            ImageSource::Render(image) => Arc::as_ptr(image) as usize,
        };
        // An address is only reused once its owner is gone.
        if self
            .by_source
            .get(&address)
            .is_some_and(|(s, _)| !s.alive())
        {
            self.by_source.retain(|_, (s, _)| s.alive());
        }
        self.by_source
            .entry(address)
            .or_insert_with(|| match source {
                ImageSource::Image(image) => (Source::Image(Arc::downgrade(image)), decode(image)),
                ImageSource::Render(image) => {
                    (Source::Render(Arc::downgrade(image)), from_frame(image))
                }
            })
            .1
            .as_ref()
    }
}
fn decode(image: &Image) -> Option<Picture> {
    if image.format == ImageFormat::Svg {
        let source = std::str::from_utf8(&image.bytes).ok()?;
        let glyph = rune::Icon::from_restricted_svg(format!("image-{}", image.id), source).ok()?;
        let [_, _, w, h] = glyph.view_box().unwrap_or([0.0, 0.0, 16.0, 16.0]);
        return Some(Picture {
            size: [w, h],
            look: Look::Vector(glyph),
        });
    }
    let pixels = image::load_from_memory(&image.bytes).ok()?.into_rgba8();
    let (w, h) = pixels.dimensions();
    Some(Picture {
        size: [w as f32, h as f32],
        look: Look::Pixels(rune::Pixels::from_rgba(w, h, pixels.into_raw())),
    })
}
fn from_frame(image: &RenderImage) -> Option<Picture> {
    let size = image.size(0);
    let (w, h) = (size.width.0 as u32, size.height.0 as u32);
    let mut rgba = image.as_bytes(0)?.to_vec();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some(Picture {
        size: [w as f32, h as f32],
        look: Look::Pixels(rune::Pixels::from_rgba(w, h, rgba)),
    })
}

// --- Canvas ---

type Paint = Box<dyn FnOnce(Bounds<Pixels>, &mut Window, &mut App)>;
/// Draws with code. Here the code also runs to describe what it draws, which Rune then keeps
/// showing: a frame that only brings new pixels never gets to the element tree.
pub struct Canvas {
    style: StyleRefinement,
    paint: Paint,
}
pub fn canvas<T: 'static>(
    prepaint: impl FnOnce(Bounds<Pixels>, &mut Window, &mut App) -> T + 'static,
    paint: impl FnOnce(Bounds<Pixels>, T, &mut Window, &mut App) + 'static,
) -> Canvas {
    Canvas {
        style: StyleRefinement::default(),
        paint: Box::new(move |bounds, window, cx| {
            let prepared = prepaint(bounds, window, cx);
            paint(bounds, prepared, window, cx);
        }),
    }
}
impl Styled for Canvas {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

/// What a canvas's closures asked for.
#[derive(Default)]
pub(crate) struct Painted {
    pub cursor: Option<CursorStyle>,
    pub quads: Vec<PaintQuad>,
    pub images: Vec<PaintedImage>,
}
#[derive(Clone, PartialEq)]
struct ShownImage {
    clip: Bounds<Pixels>,
    bounds: Bounds<Pixels>,
    exact: bool,
    plain: bool,
}
#[derive(Default, PartialEq)]
struct Shown {
    cursor: Option<CursorStyle>,
    quads: Vec<PaintQuad>,
    images: Vec<ShownImage>,
}
struct OwnSurface {
    surface: rune::NativeSurface,
    /// The picture instead, on Rune's CPU renderer: that paints nothing where a surface is.
    plain: Option<rune::Pixels>,
    image: Option<ImageId>,
    frames: u64,
}
impl OwnSurface {
    fn new(window: &Option<rune::WindowHandle>) -> Self {
        Self {
            surface: crate::surfaces::new_surface(window),
            plain: None,
            image: None,
            frames: 0,
        }
    }
}
#[allow(clippy::type_complexity)]
#[derive(Default)]
pub(crate) struct CanvasState {
    pub listeners: Vec<(
        TypeId,
        Rc<RefCell<dyn FnMut(&dyn Any, DispatchPhase, &mut Window, &mut App)>>,
    )>,
    pub hovered: Rc<Cell<bool>>,
    pub takes_pointer: bool,
    pub next: Painted,
    pub bounds: Option<Bounds<Pixels>>,
    /// Whether the frame being drawn has it.
    pub live: bool,
    shown: Shown,
    own: Vec<OwnSurface>,
}
impl Canvas {
    /// Runs the closures for `key`. Whether something other than pixels changed.
    pub(crate) fn run(self, key: ElementKey, window: &mut Window, cx: &mut App) -> bool {
        let state = window.canvases.entry(key).or_default();
        state.next = Painted::default();
        state.listeners.clear();
        state.live = true;
        let Some(bounds) = state.bounds else {
            return true;
        };
        let outer = window.painting.replace(key);
        (self.paint)(bounds, window, cx);
        window.painting = outer;

        let scale = window.scale;
        let Some(state) = window.canvases.get_mut(&key) else {
            return true;
        };
        let painted = std::mem::take(&mut state.next);
        state
            .own
            .resize_with(painted.images.len(), || OwnSurface::new(&window.native));
        let images = painted
            .images
            .iter()
            .zip(&mut state.own)
            .map(|(op, own)| {
                let gpu = crate::surfaces::size(op.image.id);
                let pixels = gpu.unwrap_or_else(|| {
                    let size = op.image.size(0);
                    [size.width.0, size.height.0]
                });
                if own.image != Some(op.image.id) {
                    own.push(&op.image, &window.native);
                }
                ShownImage {
                    clip: op.clip,
                    bounds: op.bounds,
                    plain: own.plain.is_some(),
                    exact: (pixels[0] / scale - op.bounds.size.width.0).abs() < 1.0
                        && (pixels[1] / scale - op.bounds.size.height.0).abs() < 1.0,
                }
            })
            .collect();
        let shown = Shown {
            cursor: painted.cursor,
            quads: painted.quads,
            images,
        };
        let changed = shown != state.shown;
        state.shown = shown;
        changed
    }
}
impl OwnSurface {
    fn push(&mut self, image: &RenderImage, window: &Option<rune::WindowHandle>) {
        self.frames += 1;
        self.image = Some(image.id);
        if crate::surfaces::size(image.id).is_some() {
            return crate::surfaces::push(image.id, &self.surface, self.frames);
        }
        let size = image.size(0);
        let Some(bytes) = image.as_bytes(0) else {
            return;
        };
        let (width, height) = (size.width.0 as u32, size.height.0 as u32);
        if crate::surfaces::adapter().is_none() {
            let mut rgba = bytes.to_vec();
            rgba.as_chunks_mut::<4>()
                .0
                .iter_mut()
                .for_each(|p| p.swap(0, 2));
            self.plain
                .get_or_insert_with(rune::Pixels::new)
                .set(width, height, rgba);
            return crate::surfaces::redraw(window);
        }
        self.plain = None;
        let frame = crate::surfaces::bgra_frame(width, height, bytes);
        let _ = self.surface.push_bytes(frame, self.frames);
    }
}
impl CanvasState {
    fn draw(&self, mut e: El) -> El {
        let Some(bounds) = self.bounds else { return e };
        let at = |b: &Bounds<Pixels>, from: Point<Pixels>| {
            el().absolute((b.origin.x - from.x).0, (b.origin.y - from.y).0)
                .size(b.size.width.0, b.size.height.0)
        };
        for quad in &self.shown.quads {
            e = e.child(at(&quad.bounds, bounds.origin).fill(rune_color(quad.color.0)));
        }
        for (image, own) in self.shown.images.iter().zip(&self.own) {
            let mut picture = at(&image.bounds, image.clip.origin);
            picture = if let Some(pixels) = &own.plain {
                picture.pixels(pixels)
            } else if image.exact {
                picture
                    .native_surface(&own.surface, SurfaceFit::Fill)
                    .surface_anchor(rune::Align::Start, rune::Align::Start)
                    .surface_unscaled(true)
            } else {
                picture.native_surface(&own.surface, SurfaceFit::Stretch)
            };
            e = e.child(
                at(&image.clip, bounds.origin)
                    .clip_x()
                    .clip_y()
                    .child(picture),
            );
        }
        if let Some(cursor) = self.shown.cursor {
            e = e.cursor(cursor.rune());
        }
        e
    }
}
impl Element for Canvas {
    fn lower(mut self: Box<Self>, cx: &mut Lower) -> El {
        let key = cx.place;
        let window = cx.window.id();
        let style = std::mem::take(&mut self.style);
        self.run(key, cx.window, cx.app);
        let state = &cx.window.canvases[&key];
        let mut e = state.draw(paint_el(size_el(el(), &style, cx), &style, false));
        if state.takes_pointer {
            let hovered = state.hovered.clone();
            e = e.on_hover_change(move |h: &mut Host, inside, tx| {
                hovered.set(inside);
                h.event(window, tx, |window, cx| window.move_again(cx));
            });
        }
        // Keyed, or another canvas in the same place never hears where it is.
        e.key(key_name(key))
            .on_layout_tx(move |h: &mut Host, rect, tx| {
                h.event(window, tx, |window, _| {
                    window.canvas_laid_out(key, Bounds::from_rect(rect))
                });
            })
    }
    fn into_canvas(self: Box<Self>) -> Option<Canvas> {
        Some(*self)
    }
    fn canvas(&self) -> bool {
        true
    }
}

/// A line for [`Cow`] text, which a few labels are.
impl IntoElement for Cow<'static, str> {
    fn into_any_element(self) -> AnyElement {
        AnyElement::new(SharedString::from(self))
    }
}

pub(crate) fn payload() -> DragPayload {
    /// The value itself stays in the app: it isn't `Send`, and only this process reads it.
    struct Token;
    DragPayload::new(Token)
}

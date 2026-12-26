//! Entities, observers and effects: GPUI's app model, reduced to what the shell uses.
use std::any::{Any, TypeId};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use futures::channel::oneshot;

use crate::executor::Foreground;
use crate::*;

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntityId(u64);
impl EntityId {
    pub fn as_u64(self) -> u64 {
        self.0
    }
}
impl std::fmt::Display for EntityId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

struct Handle {
    id: EntityId,
    type_id: TypeId,
    dropped: Weak<RefCell<Vec<EntityId>>>,
}
impl Drop for Handle {
    fn drop(&mut self) {
        if let Some(dropped) = self.dropped.upgrade() {
            dropped.borrow_mut().push(self.id);
        }
    }
}

#[derive(Clone)]
pub struct AnyEntity(Rc<Handle>);
impl AnyEntity {
    pub fn entity_id(&self) -> EntityId {
        self.0.id
    }
    pub fn downcast<T: 'static>(self) -> std::result::Result<Entity<T>, Self> {
        if self.0.type_id == TypeId::of::<T>() {
            Ok(Entity(self.0, PhantomData))
        } else {
            Err(self)
        }
    }
}
pub struct Entity<T>(Rc<Handle>, PhantomData<fn(T) -> T>);
pub struct WeakEntity<T>(std::rc::Weak<Handle>, EntityId, PhantomData<fn(T) -> T>);
impl<T> Clone for Entity<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), PhantomData)
    }
}
impl<T> Clone for WeakEntity<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), self.1, PhantomData)
    }
}
impl<T> PartialEq for Entity<T> {
    fn eq(&self, o: &Self) -> bool {
        self.0.id == o.0.id
    }
}
impl<T> Eq for Entity<T> {}
impl<T> Hash for Entity<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.id.hash(state);
    }
}
impl<T> PartialEq for WeakEntity<T> {
    fn eq(&self, o: &Self) -> bool {
        self.1 == o.1
    }
}
impl<T> Eq for WeakEntity<T> {}
impl<T> std::fmt::Debug for Entity<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Entity({})", self.0.id)
    }
}
impl<T> std::fmt::Debug for WeakEntity<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WeakEntity({})", self.1)
    }
}
impl<T: 'static> Entity<T> {
    pub fn entity_id(&self) -> EntityId {
        self.0.id
    }
    pub fn downgrade(&self) -> WeakEntity<T> {
        WeakEntity(Rc::downgrade(&self.0), self.0.id, PhantomData)
    }
    pub fn into_any(self) -> AnyEntity {
        AnyEntity(self.0)
    }
    pub fn read<'a>(&self, cx: &'a App) -> &'a T {
        cx.accessed.borrow_mut().insert(self.0.id);
        cx.entities
            .get(&self.0.id)
            .and_then(|slot| slot.as_ref())
            .unwrap_or_else(|| {
                panic!(
                    "read {} while it is being updated",
                    std::any::type_name::<T>()
                )
            })
            .downcast_ref()
            .expect("entity type")
    }
    pub fn read_with<R, C: AppContext>(&self, cx: &C, f: impl FnOnce(&T, &App) -> R) -> R {
        cx.read_entity(self, f)
    }
    pub fn update<R, C: AppContext>(
        &self,
        cx: &mut C,
        f: impl FnOnce(&mut T, &mut Context<T>) -> R,
    ) -> R {
        cx.update_entity(self, f)
    }
}
impl<T: 'static> WeakEntity<T> {
    pub fn entity_id(&self) -> EntityId {
        self.1
    }
    pub fn upgrade(&self) -> Option<Entity<T>> {
        Some(Entity(self.0.upgrade()?, PhantomData))
    }
    pub fn update<C: AppContext, R>(
        &self,
        cx: &mut C,
        f: impl FnOnce(&mut T, &mut Context<T>) -> R,
    ) -> Result<R> {
        let entity = self.upgrade().ok_or_else(|| anyhow!("entity released"))?;
        Ok(cx.update_entity(&entity, f))
    }
    pub fn read_with<C: AppContext, R>(&self, cx: &C, f: impl FnOnce(&T, &App) -> R) -> Result<R> {
        let entity = self.upgrade().ok_or_else(|| anyhow!("entity released"))?;
        Ok(cx.read_entity(&entity, f))
    }
    /// Runs `f` in the window the entity was last drawn in.
    pub fn update_in<C: AppContext, R>(
        &self,
        cx: &mut C,
        f: impl FnOnce(&mut T, &mut Window, &mut Context<T>) -> R,
    ) -> Result<R> {
        let entity = self.upgrade().ok_or_else(|| anyhow!("entity released"))?;
        let window = cx
            .window_of(entity.entity_id())
            .ok_or_else(|| anyhow!("entity has no window"))?;
        cx.update_window(window, |_, window, cx| {
            entity.update(cx, |this, cx| f(this, window, cx))
        })
    }
}

pub trait Global: 'static {}
pub trait EventEmitter<E: Any>: 'static {}

/// Runs its closure when dropped unless detached.
#[must_use]
pub struct Subscription(Option<Box<dyn FnOnce()>>);
impl Subscription {
    pub fn new(unsubscribe: impl FnOnce() + 'static) -> Self {
        Self(Some(Box::new(unsubscribe)))
    }
    pub fn detach(mut self) {
        self.0 = None;
    }
}
impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(unsubscribe) = self.0.take() {
            unsubscribe();
        }
    }
}

/// Callbacks by key. A callback is taken out while it runs, so it may subscribe or unsubscribe.
pub(crate) struct Subscribers<K, F>(Rc<RefCell<BTreeMap<K, Vec<Entry<F>>>>>);
struct Entry<F> {
    alive: Rc<Cell<bool>>,
    callback: Option<F>,
}
impl<K, F> Default for Subscribers<K, F> {
    fn default() -> Self {
        Self(Rc::default())
    }
}
impl<K, F> Clone for Subscribers<K, F> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<K: Ord + Clone + 'static, F: 'static> Subscribers<K, F> {
    pub fn insert(&self, key: K, callback: F) -> Subscription {
        let alive = Rc::new(Cell::new(true));
        self.0.borrow_mut().entry(key).or_default().push(Entry {
            alive: alive.clone(),
            callback: Some(callback),
        });
        Subscription::new(move || alive.set(false))
    }
    /// Calls everything under `key`; a callback that returns false is dropped.
    pub fn call(&self, key: &K, mut call: impl FnMut(&mut F) -> bool) {
        let count = self.0.borrow().get(key).map_or(0, Vec::len);
        for index in 0..count {
            let taken = {
                let mut map = self.0.borrow_mut();
                let Some(entry) = map.get_mut(key).and_then(|list| list.get_mut(index)) else {
                    break;
                };
                if !entry.alive.get() {
                    continue;
                }
                entry.callback.take()
            };
            let Some(mut callback) = taken else { continue };
            let keep = call(&mut callback);
            if let Some(entry) = self
                .0
                .borrow_mut()
                .get_mut(key)
                .and_then(|list| list.get_mut(index))
            {
                if keep && entry.alive.get() {
                    entry.callback = Some(callback);
                } else {
                    entry.alive.set(false);
                }
            }
        }
        let mut map = self.0.borrow_mut();
        if let Some(list) = map.get_mut(key) {
            // An entry whose callback is out belongs to a call further up the stack.
            if list.iter().all(|e| e.callback.is_some() || !e.alive.get()) {
                list.retain(|e| e.alive.get());
            }
            if list.is_empty() {
                map.remove(key);
            }
        }
    }
    pub fn remove(&self, key: &K) {
        let removed = self.0.borrow_mut().remove(key);
        drop(removed); // What its callbacks held may come back here.
    }
    pub fn remove_where(&self, mut unwanted: impl FnMut(&K) -> bool) {
        let removed: Vec<_> = self
            .0
            .borrow_mut()
            .extract_if(.., |key, _| unwanted(key))
            .collect();
        drop(removed);
    }
}

enum Effect {
    Notify(EntityId),
    Emit(EntityId, TypeId, Box<dyn Any>),
    Global(TypeId),
    Defer(Box<dyn FnOnce(&mut App)>),
}

/// Work only a Rune `Tx` can do, done at the end of the callback it was asked in.
pub(crate) enum Op {
    Open(WindowId, Box<WindowOptions>),
    Copy(String),
    CopyImage(Arc<Image>),
    OpenPaths(
        PathPromptOptions,
        oneshot::Sender<Result<Option<Vec<PathBuf>>>>,
    ),
    SavePath(
        PathBuf,
        Option<String>,
        oneshot::Sender<Result<Option<PathBuf>>>,
    ),
    OpenUrl(String),
    Quit,
}

type QuitObserver = Box<dyn FnMut(&mut App) -> Pin<Box<dyn Future<Output = ()>>>>;
type PromptBuilder = Rc<
    dyn Fn(
        PromptLevel,
        &str,
        Option<&str>,
        &[PromptButton],
        PromptHandle,
        &mut Window,
        &mut App,
    ) -> RenderablePromptHandle,
>;
type KeystrokeObserver = Box<dyn FnMut(&KeystrokeEvent, &mut Window, &mut App)>;

pub struct App {
    this: Weak<RefCell<App>>,
    entities: HashMap<EntityId, Option<Box<dyn Any>>>,
    dropped: Rc<RefCell<Vec<EntityId>>>,
    /// Entities read since a window last began to draw.
    pub(crate) accessed: RefCell<HashSet<EntityId>>,
    globals: HashMap<TypeId, Option<Box<dyn Any>>>,
    pub(crate) windows: BTreeMap<WindowId, Option<Box<Window>>>,
    /// The window each view was last drawn in.
    pub(crate) drawn_in: HashMap<EntityId, WindowId>,
    effects: VecDeque<Effect>,
    updates: usize,
    flushing: bool,
    observers: Subscribers<EntityId, Box<dyn FnMut(&mut App) -> bool>>,
    #[allow(clippy::type_complexity)]
    listeners: Subscribers<(EntityId, TypeId), Box<dyn FnMut(&dyn Any, &mut App) -> bool>>,
    global_observers: Subscribers<TypeId, Box<dyn FnMut(&mut App) -> bool>>,
    #[allow(clippy::type_complexity)]
    release: Subscribers<EntityId, Box<dyn FnMut(&mut dyn Any, &mut App) -> bool>>,
    closed: Subscribers<(), Box<dyn FnMut(&mut App, WindowId)>>,
    quit: Subscribers<(), QuitObserver>,
    pub(crate) interceptors: Subscribers<(), KeystrokeObserver>,
    pub(crate) keymap: Rc<RefCell<Vec<KeyBinding>>>,
    foreground: Arc<Foreground>,
    pub(crate) propagate: bool,
    pub(crate) drag: Option<crate::elements::Drag>,
    /// What the drag is over: the window, and the node that takes the drop.
    pub(crate) drag_target: Option<(WindowId, usize)>,
    /// The window that lost the focus during the drag, and when.
    pub(crate) drag_unfocused: Option<(WindowId, Instant)>,
    pub(crate) prompt_builder: Option<PromptBuilder>,
    pub(crate) ops: RefCell<Vec<Op>>,
    /// What the system clipboard held when it last changed; Wayland only reads it asynchronously.
    pub(crate) clipboard: Option<ClipboardItem>,
    pub(crate) assets: Rc<dyn AssetSource>,
    pub(crate) images: crate::elements::Images,
    icons: HashMap<SharedString, Option<rune::OwnedIcon>>,
    /// The views of windows no GPU has drawn yet.
    unbuilt: HashMap<WindowId, Box<dyn FnOnce(&mut Window, &mut App)>>,
}

impl App {
    pub(crate) fn new_cell(assets: Rc<dyn AssetSource>) -> Rc<RefCell<Self>> {
        Rc::new_cyclic(|this| {
            RefCell::new(Self {
                this: this.clone(),
                entities: HashMap::new(),
                dropped: Rc::default(),
                accessed: RefCell::default(),
                globals: HashMap::new(),
                windows: BTreeMap::new(),
                drawn_in: HashMap::new(),
                effects: VecDeque::new(),
                updates: 0,
                flushing: false,
                observers: Default::default(),
                listeners: Default::default(),
                global_observers: Default::default(),
                release: Default::default(),
                closed: Default::default(),
                quit: Default::default(),
                interceptors: Default::default(),
                keymap: Rc::default(),
                foreground: Arc::default(),
                propagate: true,
                drag: None,
                drag_target: None,
                drag_unfocused: None,
                prompt_builder: None,
                ops: RefCell::default(),
                clipboard: None,
                assets,
                images: Default::default(),
                icons: HashMap::new(),
                unbuilt: HashMap::new(),
            })
        })
    }

    /// Whether the entity still exists.
    pub(crate) fn is_alive(&self, id: EntityId) -> bool {
        self.entities.contains_key(&id)
    }
    /// The SVG asset at `path`, read once.
    pub(crate) fn icon(&mut self, path: &SharedString) -> Option<rune::OwnedIcon> {
        if let Some(icon) = self.icons.get(path) {
            return icon.clone();
        }
        let source = self.assets.load(path).ok().flatten();
        let icon = source
            .as_deref()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .map(|source| rune::OwnedIcon::svg(path.as_str(), one_color(source)));
        self.icons.insert(path.clone(), icon.clone());
        icon
    }

    pub(crate) fn foreground(&self) -> &Arc<Foreground> {
        &self.foreground
    }

    /// Runs `f`, then everything it set off.
    pub fn update<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.updates += 1;
        let result = f(self);
        if self.updates == 1 && !self.flushing {
            self.flush();
        }
        self.updates -= 1;
        result
    }

    fn flush(&mut self) {
        self.flushing = true;
        loop {
            let dropped = std::mem::take(&mut *self.dropped.borrow_mut());
            for id in dropped {
                self.release_entity(id);
            }
            match self.effects.pop_front() {
                Some(Effect::Notify(id)) => self.apply_notify(id),
                Some(Effect::Emit(id, kind, event)) => {
                    let listeners = self.listeners.clone();
                    listeners.call(&(id, kind), |f| f(&*event, self));
                }
                Some(Effect::Global(kind)) => {
                    let observers = self.global_observers.clone();
                    observers.call(&kind, |f| f(self));
                }
                Some(Effect::Defer(f)) => f(self),
                None if self.dropped.borrow().is_empty() => break,
                None => {}
            }
        }
        self.flushing = false;
        self.close_removed_windows();
    }

    fn apply_notify(&mut self, id: EntityId) {
        for window in self.windows.values_mut().flatten() {
            window.entity_changed(id);
        }
        let observers = self.observers.clone();
        observers.call(&id, |f| f(self));
    }

    fn release_entity(&mut self, id: EntityId) {
        let Some(Some(mut entity)) = self.entities.remove(&id) else {
            return;
        };
        self.drawn_in.remove(&id);
        self.observers.remove(&id);
        self.listeners.remove_where(|(emitter, _)| *emitter == id);
        let release = self.release.clone();
        release.call(&id, |f| f(&mut *entity, self));
        release.remove(&id);
    }

    fn close_removed_windows(&mut self) {
        let removed: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|(_, w)| w.as_ref().is_some_and(|w| w.removed))
            .map(|(id, _)| *id)
            .collect();
        for id in removed {
            let window = self.windows.remove(&id).flatten();
            // One that closed before it had a view. `is_opening` would wait for it forever.
            let build = self.unbuilt.remove(&id);
            crate::window::forget(id);
            crate::a11y::forget(id);
            if let Some(handle) = window.as_ref().and_then(|w| w.native.clone()) {
                handle.close();
            }
            self.update(|cx| {
                drop((window, build));
                let closed = cx.closed.clone();
                closed.call(&(), |f| {
                    f(cx, id);
                    true
                });
            });
        }
    }

    pub(crate) fn push_op(&self, op: Op) {
        self.ops.borrow_mut().push(op);
        self.foreground.wake();
    }

    pub fn notify(&mut self, id: EntityId) {
        let queued = self
            .effects
            .iter()
            .any(|e| matches!(e, Effect::Notify(other) if *other == id));
        if !queued {
            self.effects.push_back(Effect::Notify(id));
        }
        if self.updates == 0 && !self.flushing {
            self.flush();
        }
    }

    pub fn defer(&mut self, f: impl FnOnce(&mut Self) + 'static) {
        self.effects.push_back(Effect::Defer(Box::new(f)));
    }

    pub fn to_async(&self) -> AsyncApp {
        AsyncApp {
            app: self.this.clone(),
            foreground: self.foreground.clone(),
        }
    }
    pub fn background_executor(&self) -> &BackgroundExecutor {
        &BackgroundExecutor
    }
    pub fn foreground_executor(&self) -> ForegroundExecutor {
        ForegroundExecutor(self.foreground.clone())
    }
    pub fn spawn<F, R>(&self, f: F) -> Task<R>
    where
        F: AsyncFnOnce(&mut AsyncApp) -> R + 'static,
        R: 'static,
    {
        let mut cx = self.to_async();
        self.foreground_executor()
            .spawn(async move { f(&mut cx).await })
    }

    pub fn has_global<G: Global>(&self) -> bool {
        self.globals.contains_key(&TypeId::of::<G>())
    }
    pub fn try_global<G: Global>(&self) -> Option<&G> {
        self.globals
            .get(&TypeId::of::<G>())?
            .as_ref()
            .and_then(|g| g.downcast_ref())
    }
    pub fn global<G: Global>(&self) -> &G {
        self.try_global()
            .unwrap_or_else(|| panic!("no global {}", std::any::type_name::<G>()))
    }
    pub fn global_mut<G: Global>(&mut self) -> &mut G {
        self.effects.push_back(Effect::Global(TypeId::of::<G>()));
        self.globals
            .get_mut(&TypeId::of::<G>())
            .and_then(|g| g.as_mut())
            .and_then(|g| g.downcast_mut())
            .unwrap_or_else(|| panic!("no global {}", std::any::type_name::<G>()))
    }
    pub fn default_global<G: Global + Default>(&mut self) -> &mut G {
        if !self.has_global::<G>() {
            self.set_global(G::default());
        }
        self.global_mut()
    }
    pub fn set_global<G: Global>(&mut self, global: G) {
        let kind = TypeId::of::<G>();
        self.globals.insert(kind, Some(Box::new(global)));
        self.effects.push_back(Effect::Global(kind));
    }
    pub fn remove_global<G: Global>(&mut self) -> G {
        *self
            .globals
            .remove(&TypeId::of::<G>())
            .flatten()
            .expect("global")
            .downcast()
            .expect("global type")
    }
    pub fn update_global<G: Global, R>(&mut self, f: impl FnOnce(&mut G, &mut Self) -> R) -> R {
        let kind = TypeId::of::<G>();
        let mut global = self
            .globals
            .get_mut(&kind)
            .and_then(Option::take)
            .unwrap_or_else(|| panic!("no global {}", std::any::type_name::<G>()));

        self.update(|cx| {
            let result = f(global.downcast_mut().expect("global type"), cx);
            cx.globals.insert(kind, Some(global));
            cx.effects.push_back(Effect::Global(kind));
            result
        })
    }
    pub fn observe_global<G: Global>(
        &mut self,
        mut f: impl FnMut(&mut Self) + 'static,
    ) -> Subscription {
        self.global_observers.insert(
            TypeId::of::<G>(),
            Box::new(move |cx| {
                f(cx);
                true
            }),
        )
    }
    pub fn observe<W: 'static>(
        &mut self,
        entity: &Entity<W>,
        mut f: impl FnMut(Entity<W>, &mut Self) + 'static,
    ) -> Subscription {
        let weak = entity.downgrade();
        self.observers.insert(
            entity.entity_id(),
            Box::new(move |cx| match weak.upgrade() {
                Some(entity) => {
                    f(entity, cx);
                    true
                }
                None => false,
            }),
        )
    }
    pub fn subscribe<T: EventEmitter<E>, E: 'static>(
        &mut self,
        entity: &Entity<T>,
        mut f: impl FnMut(Entity<T>, &E, &mut Self) + 'static,
    ) -> Subscription {
        let weak = entity.downgrade();
        self.listeners.insert(
            (entity.entity_id(), TypeId::of::<E>()),
            Box::new(move |event, cx| match weak.upgrade() {
                Some(entity) => {
                    f(entity, event.downcast_ref().expect("event type"), cx);
                    true
                }
                None => false,
            }),
        )
    }
    pub fn on_window_closed(&self, f: impl FnMut(&mut Self, WindowId) + 'static) -> Subscription {
        self.closed.insert((), Box::new(f))
    }
    pub fn on_app_quit<F: Future<Output = ()> + 'static>(
        &self,
        mut f: impl FnMut(&mut Self) -> F + 'static,
    ) -> Subscription {
        self.quit.insert((), Box::new(move |cx| Box::pin(f(cx))))
    }
    /// Starts every quit handler and returns what they still have to finish.
    pub(crate) fn begin_quit(&mut self) -> Vec<Pin<Box<dyn Future<Output = ()>>>> {
        let mut pending = Vec::new();
        self.update(|cx| {
            let quit = cx.quit.clone();
            quit.call(&(), |f| {
                pending.push(f(cx));
                true
            });
        });
        pending
    }
    pub fn intercept_keystrokes(
        &mut self,
        f: impl FnMut(&KeystrokeEvent, &mut Window, &mut Self) + 'static,
    ) -> Subscription {
        self.interceptors.insert((), Box::new(f))
    }

    pub fn windows(&self) -> Vec<AnyWindowHandle> {
        self.windows
            .iter()
            .filter(|(_, w)| w.as_ref().is_none_or(|w| !w.removed))
            .map(|(id, _)| AnyWindowHandle::new(*id))
            .collect()
    }
    pub fn active_window(&self) -> Option<AnyWindowHandle> {
        self.windows
            .iter()
            .find(|(_, w)| w.as_ref().is_some_and(|w| w.active))
            .map(|(id, _)| AnyWindowHandle::new(*id))
    }
    pub fn refresh_windows(&mut self) {
        for window in self.windows.values_mut().flatten() {
            window.refresh();
        }
        self.foreground.wake();
    }
    pub fn open_window<V: Render>(
        &mut self,
        options: WindowOptions,
        build: impl FnOnce(&mut Window, &mut Self) -> Entity<V> + 'static,
    ) -> Task<Result<WindowHandle<V>>> {
        let id = WindowId(next_id());
        let handle = WindowHandle::new(id);
        let (built, opening) = oneshot::channel();
        self.update(|cx| {
            cx.windows
                .insert(id, Some(Box::new(Window::new(id, &options))));
            // The view may ask what the GPU can do, which is known once a window was drawn on it.
            let build = move |window: &mut Window, cx: &mut Self| {
                let root = build(window, cx);
                window.root = Some(root.into());
                let _ = built.send(());
            };
            cx.unbuilt.insert(id, Box::new(build));
            cx.push_op(Op::Open(id, Box::new(options)));
        });
        self.spawn(async move |_| {
            opening
                .await
                .map_err(|_| anyhow!("window closed before it opened"))?;
            Ok(handle)
        })
    }
    /// The window on this Wayland surface.
    pub(crate) fn window_on(&self, surface: usize) -> Option<WindowId> {
        let on = |w: &Window| w.native.as_ref().and_then(crate::hold::surface) == Some(surface);
        self.windows
            .iter()
            .find(|(_, w)| w.as_ref().is_some_and(|w| on(w)))
            .map(|(id, _)| *id)
    }
    /// The windows where movement of the fingers is still being played back.
    pub(crate) fn playing(&self) -> Vec<WindowId> {
        self.windows
            .iter()
            .filter(|(_, w)| w.as_ref().is_some_and(|w| w.fingers.is_some()))
            .map(|(id, _)| *id)
            .collect()
    }
    /// Whether there are windows, and none of them has a view yet.
    pub(crate) fn is_opening(&self) -> bool {
        !self.unbuilt.is_empty() && self.unbuilt.len() == self.windows.len()
    }
    pub(crate) fn is_unbuilt(&self, id: WindowId) -> bool {
        self.unbuilt.contains_key(&id)
    }
    /// Makes the view of a window that has none yet.
    pub(crate) fn build(&mut self, id: WindowId) {
        if let Some(build) = self.unbuilt.remove(&id) {
            let _ = self.with_window(id, build);
        }
    }

    pub fn graphical_environment(&self) -> Option<&'static str> {
        std::env::var_os("WAYLAND_DISPLAY").map(|_| "wayland")
    }
    pub fn compositor_name(&self) -> &'static str {
        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
            "Hyprland"
        } else {
            "Wayland"
        }
    }
    pub fn quit(&self) {
        self.push_op(Op::Quit);
    }
    pub fn activate(&self, _ignoring_other_apps: bool) {}
    pub fn open_url(&self, url: &str) {
        self.push_op(Op::OpenUrl(url.to_owned()));
    }
    pub fn read_from_clipboard(&self) -> Option<ClipboardItem> {
        self.clipboard.clone()
    }
    pub fn write_to_clipboard(&mut self, item: ClipboardItem) {
        if let Some(text) = item.text() {
            self.push_op(Op::Copy(text));
        } else if let Some(ClipboardEntry::Image(image)) = item.entries.first() {
            self.push_op(Op::CopyImage(Arc::new(image.clone())));
        }
        self.clipboard = Some(item);
    }
    pub fn prompt_for_paths(
        &self,
        options: PathPromptOptions,
    ) -> oneshot::Receiver<Result<Option<Vec<PathBuf>>>> {
        let (tx, rx) = oneshot::channel();
        self.push_op(Op::OpenPaths(options, tx));
        rx
    }
    pub fn prompt_for_new_path(
        &self,
        directory: &Path,
        name: Option<&str>,
    ) -> oneshot::Receiver<Result<Option<PathBuf>>> {
        let (tx, rx) = oneshot::channel();
        self.push_op(Op::SavePath(
            directory.to_owned(),
            name.map(str::to_owned),
            tx,
        ));
        rx
    }
    #[allow(clippy::type_complexity)]
    pub fn set_prompt_builder(
        &mut self,
        f: impl Fn(
            PromptLevel,
            &str,
            Option<&str>,
            &[PromptButton],
            PromptHandle,
            &mut Window,
            &mut Self,
        ) -> RenderablePromptHandle
        + 'static,
    ) {
        self.prompt_builder = Some(Rc::new(f));
    }
    pub fn bind_keys(&mut self, bindings: impl IntoIterator<Item = KeyBinding>) {
        self.keymap.borrow_mut().extend(bindings);
    }
    pub fn stop_propagation(&mut self) {
        self.propagate = false;
    }
    pub fn propagate(&mut self) {
        self.propagate = true;
    }
    /// Notes the focus of window `id`, for [`Self::drag_blinked`].
    pub(crate) fn drag_focus(&mut self, id: WindowId, focused: bool) {
        if self.drag.is_some() && !focused {
            self.drag_unfocused = Some((id, Instant::now()));
        }
    }
    /// Whether a window lost the focus during this drag and got it straight back. wlroots does that
    /// when the button is let go, and Rune takes the loss for a reason to cancel the drag, just
    /// before it hears of the drop. A drag that ends while the window is still without focus was
    /// really interrupted.
    pub(crate) fn drag_blinked(&self, focused: impl Fn(WindowId) -> bool) -> bool {
        self.drag_unfocused
            .is_some_and(|(id, at)| at.elapsed() < Duration::from_secs(1) && focused(id))
    }
    pub fn has_active_drag(&self) -> bool {
        self.drag.is_some()
    }
    pub fn focus_handle(&self) -> FocusHandle {
        FocusHandle::new()
    }
    pub fn drop_image(&mut self, image: Arc<RenderImage>, _window: Option<&mut Window>) {
        crate::surfaces::unregister(image.id);
    }

    pub(crate) fn with_window<R>(
        &mut self,
        id: WindowId,
        f: impl FnOnce(&mut Window, &mut Self) -> R,
    ) -> Result<R> {
        let mut window = self
            .windows
            .get_mut(&id)
            .and_then(Option::take)
            .ok_or_else(|| anyhow!("window not available"))?;
        Ok(self.update(|cx| {
            let result = f(&mut window, cx);
            cx.windows.insert(id, Some(window));
            result
        }))
    }
}

pub trait AppContext {
    fn new<T: 'static>(&mut self, build: impl FnOnce(&mut Context<T>) -> T) -> Entity<T>;
    fn update_entity<T: 'static, R>(
        &mut self,
        entity: &Entity<T>,
        f: impl FnOnce(&mut T, &mut Context<T>) -> R,
    ) -> R;
    fn read_entity<T: 'static, R>(&self, entity: &Entity<T>, f: impl FnOnce(&T, &App) -> R) -> R;
    fn update_window<R>(
        &mut self,
        window: AnyWindowHandle,
        f: impl FnOnce(AnyView, &mut Window, &mut App) -> R,
    ) -> Result<R>;
    #[doc(hidden)]
    fn window_of(&self, entity: EntityId) -> Option<AnyWindowHandle>;
    fn background_spawn<R: Send + 'static>(
        &self,
        future: impl Future<Output = R> + Send + 'static,
    ) -> Task<R> {
        BackgroundExecutor.spawn(future)
    }
}
impl AppContext for App {
    fn new<T: 'static>(&mut self, build: impl FnOnce(&mut Context<T>) -> T) -> Entity<T> {
        self.update(|cx| {
            let id = EntityId(next_id());
            let handle = Rc::new(Handle {
                id,
                type_id: TypeId::of::<T>(),
                dropped: Rc::downgrade(&cx.dropped),
            });
            let entity = Entity(handle, PhantomData);
            cx.entities.insert(id, None);
            let value = build(&mut Context::new(cx, entity.downgrade()));
            cx.entities.insert(id, Some(Box::new(value)));
            entity
        })
    }
    fn update_entity<T: 'static, R>(
        &mut self,
        entity: &Entity<T>,
        f: impl FnOnce(&mut T, &mut Context<T>) -> R,
    ) -> R {
        self.update(|cx| {
            let id = entity.entity_id();
            cx.accessed.borrow_mut().insert(id);
            let mut value = cx
                .entities
                .get_mut(&id)
                .and_then(Option::take)
                .unwrap_or_else(|| {
                    panic!(
                        "update {} while it is already being updated",
                        std::any::type_name::<T>()
                    )
                });
            let result = f(
                value.downcast_mut().expect("entity type"),
                &mut Context::new(cx, entity.downgrade()),
            );
            cx.entities.insert(id, Some(value));
            result
        })
    }
    fn read_entity<T: 'static, R>(&self, entity: &Entity<T>, f: impl FnOnce(&T, &App) -> R) -> R {
        f(entity.read(self), self)
    }
    fn update_window<R>(
        &mut self,
        window: AnyWindowHandle,
        f: impl FnOnce(AnyView, &mut Window, &mut App) -> R,
    ) -> Result<R> {
        self.with_window(window.window_id(), |window, cx| {
            let root = window
                .root
                .clone()
                .ok_or_else(|| anyhow!("window has no view yet"))?;
            Ok(f(root, window, cx))
        })?
    }
    fn window_of(&self, entity: EntityId) -> Option<AnyWindowHandle> {
        self.drawn_in
            .get(&entity)
            .copied()
            .map(AnyWindowHandle::new)
    }
}

/// `App`, plus the entity being created or updated.
pub struct Context<'a, T> {
    app: &'a mut App,
    this: WeakEntity<T>,
}
impl<T> Deref for Context<'_, T> {
    type Target = App;
    fn deref(&self) -> &App {
        self.app
    }
}
impl<T> DerefMut for Context<'_, T> {
    fn deref_mut(&mut self) -> &mut App {
        self.app
    }
}
impl<T> std::borrow::Borrow<App> for Context<'_, T> {
    fn borrow(&self) -> &App {
        self.app
    }
}
impl<T> std::borrow::BorrowMut<App> for Context<'_, T> {
    fn borrow_mut(&mut self) -> &mut App {
        self.app
    }
}
impl<'a, T: 'static> Context<'a, T> {
    fn new(app: &'a mut App, this: WeakEntity<T>) -> Self {
        Self { app, this }
    }
    pub fn entity_id(&self) -> EntityId {
        self.this.entity_id()
    }
    pub fn entity(&self) -> Entity<T> {
        self.this.upgrade().expect("entity is alive in its context")
    }
    pub fn weak_entity(&self) -> WeakEntity<T> {
        self.this.clone()
    }
    pub fn notify(&mut self) {
        let id = self.entity_id();
        self.app.notify(id);
    }
    pub fn emit<E: 'static>(&mut self, event: E)
    where
        T: EventEmitter<E>,
    {
        self.app.effects.push_back(Effect::Emit(
            self.this.entity_id(),
            TypeId::of::<E>(),
            Box::new(event),
        ));
    }
    pub fn listener<E: ?Sized, F: Fn(&mut T, &E, &mut Window, &mut Context<T>) + 'static>(
        &self,
        f: F,
    ) -> impl Fn(&E, &mut Window, &mut App) + 'static + use<E, T, F> {
        let this = self.weak_entity();
        move |event: &E, window: &mut Window, cx: &mut App| {
            this.update(cx, |this, cx| f(this, event, window, cx)).ok();
        }
    }
    pub fn spawn<F, R>(&self, f: F) -> Task<R>
    where
        F: AsyncFnOnce(WeakEntity<T>, &mut AsyncApp) -> R + 'static,
        R: 'static,
    {
        let this = self.weak_entity();
        self.app.spawn(async move |cx| f(this, cx).await)
    }
    pub fn spawn_in<F, R>(&self, window: &Window, f: F) -> Task<R>
    where
        F: AsyncFnOnce(WeakEntity<T>, &mut AsyncWindowContext) -> R + 'static,
        R: 'static,
    {
        let this = self.weak_entity();
        let mut cx = AsyncWindowContext {
            app: self.app.to_async(),
            window: window.window_handle(),
        };
        self.app
            .foreground_executor()
            .spawn(async move { f(this, &mut cx).await })
    }
    pub fn observe<W: 'static>(
        &mut self,
        entity: &Entity<W>,
        mut f: impl FnMut(&mut T, Entity<W>, &mut Context<T>) + 'static,
    ) -> Subscription {
        let this = self.weak_entity();
        self.app.observe(entity, move |entity, cx| {
            this.update(cx, |this, cx| f(this, entity, cx)).ok();
        })
    }
    pub fn observe_global<G: Global>(
        &mut self,
        mut f: impl FnMut(&mut T, &mut Context<T>) + 'static,
    ) -> Subscription {
        let this = self.weak_entity();
        self.app.observe_global::<G>(move |cx| {
            this.update(cx, |this, cx| f(this, cx)).ok();
        })
    }
    pub fn subscribe<T2: EventEmitter<E>, E: 'static>(
        &mut self,
        entity: &Entity<T2>,
        mut f: impl FnMut(&mut T, Entity<T2>, &E, &mut Context<T>) + 'static,
    ) -> Subscription {
        let this = self.weak_entity();
        self.app.subscribe(entity, move |entity, event, cx| {
            this.update(cx, |this, cx| f(this, entity, event, cx)).ok();
        })
    }
    pub fn subscribe_in<T2: EventEmitter<E>, E: 'static>(
        &mut self,
        entity: &Entity<T2>,
        window: &Window,
        mut f: impl FnMut(&mut T, &Entity<T2>, &E, &mut Window, &mut Context<T>) + 'static,
    ) -> Subscription {
        let this = self.weak_entity();
        let window = window.window_handle();
        self.app.subscribe(entity, move |entity, event, cx| {
            let _ = window.update(cx, |_, window, cx| {
                this.update(cx, |this, cx| f(this, &entity, event, window, cx))
                    .ok();
            });
        })
    }
    pub fn on_release(&self, f: impl FnOnce(&mut T, &mut App) + 'static) -> Subscription {
        let mut f = Some(f);
        self.app.release.insert(
            self.entity_id(),
            Box::new(move |entity, cx| {
                if let Some(f) = f.take() {
                    f(entity.downcast_mut().expect("entity type"), cx);
                }
                false
            }),
        )
    }
    pub fn on_app_quit<F: Future<Output = ()> + 'static>(
        &self,
        mut f: impl FnMut(&mut T, &mut Context<T>) -> F + 'static,
    ) -> Subscription {
        let this = self.weak_entity();
        self.app.on_app_quit(move |cx| {
            let pending = this.update(cx, |this, cx| f(this, cx)).ok();
            async move {
                if let Some(pending) = pending {
                    pending.await;
                }
            }
        })
    }
    pub fn defer_in(
        &mut self,
        window: &Window,
        f: impl FnOnce(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) {
        let this = self.weak_entity();
        window.defer(self.app, move |window, cx| {
            this.update(cx, |this, cx| f(this, window, cx)).ok();
        });
    }
    pub fn on_next_frame(
        &self,
        window: &mut Window,
        f: impl FnOnce(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) {
        let this = self.weak_entity();
        window.on_next_frame(move |window, cx| {
            this.update(cx, |this, cx| f(this, window, cx)).ok();
        });
    }
    fn observe_window(
        &self,
        event: WindowSignal,
        window: &Window,
        mut f: impl FnMut(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) -> Subscription {
        let this = self.weak_entity();
        window.signals.insert(
            event,
            Box::new(move |window, cx| this.update(cx, |this, cx| f(this, window, cx)).is_ok()),
        )
    }
    pub fn observe_window_bounds(
        &self,
        window: &mut Window,
        f: impl FnMut(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) -> Subscription {
        self.observe_window(WindowSignal::Bounds, window, f)
    }
    pub fn observe_window_activation(
        &self,
        window: &mut Window,
        f: impl FnMut(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) -> Subscription {
        self.observe_window(WindowSignal::Activation, window, f)
    }
    pub fn observe_window_display(
        &self,
        window: &mut Window,
        f: impl FnMut(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) -> Subscription {
        self.observe_window(WindowSignal::Display, window, f)
    }
    pub fn observe_window_visibility(
        &self,
        window: &mut Window,
        mut f: impl FnMut(&mut T, WindowVisibility, &mut Window, &mut Context<T>) + 'static,
    ) -> Subscription {
        self.observe_window(WindowSignal::Visibility, window, move |this, window, cx| {
            f(this, window.visibility(), window, cx)
        })
    }
    fn observe_focus(
        &self,
        event: FocusSignal,
        handle: &FocusHandle,
        window: &Window,
        mut f: impl FnMut(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) -> Subscription {
        let this = self.weak_entity();
        window.focus_signals.insert(
            (event, handle.id()),
            Box::new(move |window, cx| this.update(cx, |this, cx| f(this, window, cx)).is_ok()),
        )
    }
    pub fn on_focus(
        &mut self,
        handle: &FocusHandle,
        window: &mut Window,
        f: impl FnMut(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) -> Subscription {
        self.observe_focus(FocusSignal::Focus, handle, window, f)
    }
    pub fn on_blur(
        &mut self,
        handle: &FocusHandle,
        window: &mut Window,
        f: impl FnMut(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) -> Subscription {
        self.observe_focus(FocusSignal::Blur, handle, window, f)
    }
}
impl<T: 'static> AppContext for Context<'_, T> {
    fn new<U: 'static>(&mut self, build: impl FnOnce(&mut Context<U>) -> U) -> Entity<U> {
        self.app.new(build)
    }
    fn update_entity<U: 'static, R>(
        &mut self,
        entity: &Entity<U>,
        f: impl FnOnce(&mut U, &mut Context<U>) -> R,
    ) -> R {
        self.app.update_entity(entity, f)
    }
    fn read_entity<U: 'static, R>(&self, entity: &Entity<U>, f: impl FnOnce(&U, &App) -> R) -> R {
        self.app.read_entity(entity, f)
    }
    fn update_window<R>(
        &mut self,
        window: AnyWindowHandle,
        f: impl FnOnce(AnyView, &mut Window, &mut App) -> R,
    ) -> Result<R> {
        self.app.update_window(window, f)
    }
    fn window_of(&self, entity: EntityId) -> Option<AnyWindowHandle> {
        self.app.window_of(entity)
    }
}

/// The app from inside a foreground task. Every call panics once the app is gone, but by then no
/// foreground task runs.
#[derive(Clone)]
pub struct AsyncApp {
    app: Weak<RefCell<App>>,
    foreground: Arc<Foreground>,
}
impl AsyncApp {
    fn cell(&self) -> Rc<RefCell<App>> {
        self.app.upgrade().expect("the app outlives its tasks")
    }
    pub fn update<R>(&self, f: impl FnOnce(&mut App) -> R) -> R {
        self.cell().borrow_mut().update(f)
    }
    pub fn background_executor(&self) -> &BackgroundExecutor {
        &BackgroundExecutor
    }
    pub fn foreground_executor(&self) -> ForegroundExecutor {
        ForegroundExecutor(self.foreground.clone())
    }
    pub fn spawn<F, R>(&self, f: F) -> Task<R>
    where
        F: AsyncFnOnce(&mut AsyncApp) -> R + 'static,
        R: 'static,
    {
        let mut cx = self.clone();
        self.foreground_executor()
            .spawn(async move { f(&mut cx).await })
    }
    pub fn read_global<G: Global, R>(&self, f: impl FnOnce(&G, &App) -> R) -> R {
        self.update(|cx| f(cx.global::<G>(), cx))
    }
}
impl AppContext for AsyncApp {
    fn new<T: 'static>(&mut self, build: impl FnOnce(&mut Context<T>) -> T) -> Entity<T> {
        self.cell().borrow_mut().new(build)
    }
    fn update_entity<T: 'static, R>(
        &mut self,
        entity: &Entity<T>,
        f: impl FnOnce(&mut T, &mut Context<T>) -> R,
    ) -> R {
        self.cell().borrow_mut().update_entity(entity, f)
    }
    fn read_entity<T: 'static, R>(&self, entity: &Entity<T>, f: impl FnOnce(&T, &App) -> R) -> R {
        self.cell().borrow().read_entity(entity, f)
    }
    fn update_window<R>(
        &mut self,
        window: AnyWindowHandle,
        f: impl FnOnce(AnyView, &mut Window, &mut App) -> R,
    ) -> Result<R> {
        let cell = self
            .app
            .upgrade()
            .ok_or_else(|| anyhow!("the app has quit"))?;

        cell.borrow_mut().update_window(window, f)
    }
    fn window_of(&self, entity: EntityId) -> Option<AnyWindowHandle> {
        self.cell().borrow().window_of(entity)
    }
}
#[derive(Clone)]
pub struct AsyncWindowContext {
    app: AsyncApp,
    window: AnyWindowHandle,
}
impl Deref for AsyncWindowContext {
    type Target = AsyncApp;
    fn deref(&self) -> &AsyncApp {
        &self.app
    }
}
impl DerefMut for AsyncWindowContext {
    fn deref_mut(&mut self) -> &mut AsyncApp {
        &mut self.app
    }
}
impl AsyncWindowContext {
    pub fn window_handle(&self) -> AnyWindowHandle {
        self.window
    }
    pub fn update<R>(&mut self, f: impl FnOnce(&mut Window, &mut App) -> R) -> Result<R> {
        self.app
            .update_window(self.window, |_, window, cx| f(window, cx))
    }
}
impl AppContext for AsyncWindowContext {
    fn new<T: 'static>(&mut self, build: impl FnOnce(&mut Context<T>) -> T) -> Entity<T> {
        self.app.new(build)
    }
    fn update_entity<T: 'static, R>(
        &mut self,
        entity: &Entity<T>,
        f: impl FnOnce(&mut T, &mut Context<T>) -> R,
    ) -> R {
        self.app.update_entity(entity, f)
    }
    fn read_entity<T: 'static, R>(&self, entity: &Entity<T>, f: impl FnOnce(&T, &App) -> R) -> R {
        self.app.read_entity(entity, f)
    }
    fn update_window<R>(
        &mut self,
        window: AnyWindowHandle,
        f: impl FnOnce(AnyView, &mut Window, &mut App) -> R,
    ) -> Result<R> {
        self.app.update_window(window, f)
    }
    fn window_of(&self, _: EntityId) -> Option<AnyWindowHandle> {
        // Tasks spawned in a window stay with it, whether or not the view has been drawn yet.
        Some(self.window)
    }
}

/// How entity updates that need `T: Focusable` or views reach GPUI-style handles.
pub trait Focusable: 'static {
    fn focus_handle(&self, cx: &App) -> FocusHandle;
}
impl<T: Focusable> Focusable for Entity<T> {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus_handle(cx)
    }
}

/// GPUI draws an icon as a mask, whatever its paint. Rune only gives `currentColor` ours.
fn one_color(svg: &str) -> String {
    let mut out = String::with_capacity(svg.len() + 64);
    let mut rest = svg;
    while let Some(at) = ["stroke=\"", "fill=\""]
        .iter()
        .filter_map(|a| Some(rest.find(a)? + a.len()))
        .min()
    {
        let (before, value) = rest.split_at(at);
        let end = value.find('"').unwrap_or(value.len());
        out.push_str(before);
        out.push_str(if &value[..end] == "none" {
            "none"
        } else {
            "currentColor"
        });
        rest = &value[end..];
    }
    out + rest
}
#[test]
fn icons_take_one_color() {
    let svg = r##"<svg fill="none" stroke="#000" stroke-width="2"><path fill="red"/></svg>"##;
    let want = r##"<svg fill="none" stroke="currentColor" stroke-width="2"><path fill="currentColor"/></svg>"##;
    assert_eq!(one_color(svg), want);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;

    use crate::{IntoElement, div};

    struct Nothing;
    impl AssetSource for Nothing {
        fn load(&self, _: &str) -> Result<Option<Cow<'static, [u8]>>> {
            Ok(None)
        }
        fn list(&self, _: &str) -> Result<Vec<SharedString>> {
            Ok(Vec::new())
        }
    }
    struct View;
    impl Render for View {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }
    impl EventEmitter<u8> for View {}
    fn open(app: &Rc<RefCell<App>>) -> WindowId {
        let mut app = app.borrow_mut();
        let before: Vec<_> = app.windows.keys().copied().collect();
        app.open_window(WindowOptions::default(), |_, cx| cx.new(|_| View))
            .detach();
        let id = app.windows.keys().find(|id| !before.contains(id));
        *id.expect("a window")
    }

    #[test]
    fn a_window_closed_before_it_has_a_view_holds_nothing_up() {
        let app = App::new_cell(Rc::new(Nothing));
        let first = open(&app);
        assert!(app.borrow().is_opening());
        app.borrow_mut().build(first);
        assert!(!app.borrow().is_opening());
        let second = open(&app);
        let close = |id| {
            let mut app = app.borrow_mut();
            app.with_window(id, |window, _| window.remove_window())
                .unwrap();
        };
        close(second);
        assert!(!app.borrow().is_opening() && !app.borrow().is_unbuilt(second));
        assert!(AnyWindowHandle::new(second).downcast::<View>().is_none());
        assert!(AnyWindowHandle::new(first).downcast::<View>().is_some());
    }

    #[test]
    fn a_drag_is_let_go_only_when_the_focus_comes_straight_back() {
        let app = App::new_cell(Rc::new(Nothing));
        let id = open(&app);
        let mut cx = app.borrow_mut();
        cx.drag_focus(id, false);
        assert!(!cx.drag_blinked(|_| true), "nothing is dragged");
        let view = cx.new(|_| View).into();
        cx.drag = Some(crate::elements::Drag {
            value: Rc::new(()),
            view,
        });
        assert!(!cx.drag_blinked(|_| true), "the focus stayed");
        cx.drag_focus(id, false);
        assert!(!cx.drag_blinked(|_| false), "the focus is elsewhere");
        cx.drag_focus(id, true);
        assert!(cx.drag_blinked(|other| other == id));
    }

    #[test]
    fn keys_wait_for_a_field_that_is_not_on_screen_yet() {
        let app = App::new_cell(Rc::new(Nothing));
        let id = open(&app);
        app.borrow_mut().build(id);
        let press = |key: rune::Key, mods: rune::Mods| {
            let event = KeyDownEvent {
                keystroke: Keystroke::from_rune(&key, mods, None).unwrap(),
                is_held: false,
                prefer_character_input: false,
            };
            crate::window::Early::Key(rune::KeyEvent { key, mods }, event)
        };
        let letter = || press(rune::Key::Text("a".into()), rune::Mods::default());
        let escape = || press(rune::Key::Escape, rune::Mods::default());
        let ctrl = rune::Mods {
            ctrl: true,
            ..Default::default()
        };
        let field = FocusHandle::new().for_text();
        app.borrow_mut()
            .with_window(id, |window, _| {
                window.set_focus(Some(FocusHandle::new()));
                assert!(!window.hold_early(letter()), "a page isn't a field");
                window.set_focus(Some(field.clone()));
                assert!(!window.hold_early(press(rune::Key::Command('l'), ctrl)));
                assert!(window.hold_early(letter()));
                assert!(window.hold_early(press(rune::Key::Enter, rune::Mods::default())));
                assert!(!window.hold_early(escape()));
                assert_eq!(window.early.len(), 2);
                window.field_focus = Some(field);
                assert!(!window.hold_early(letter()), "Rune has the field");
                window.set_focus(None);
                assert!(window.early.is_empty());
            })
            .unwrap();
    }

    #[test]
    fn listeners_go_with_the_entity_they_listen_to() {
        let app = App::new_cell(Rc::new(Nothing));
        let mut cx = app.borrow_mut();
        let (loud, other) = (cx.new(|_| View), cx.new(|_| View));
        for view in [&loud, &other] {
            cx.subscribe(view, |_, _: &u8, _| {}).detach();
        }
        assert_eq!(cx.listeners.0.borrow().len(), 2);
        cx.update(|_| drop(loud));
        assert_eq!(cx.listeners.0.borrow().len(), 1);
    }
}

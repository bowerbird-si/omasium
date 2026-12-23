//! The shell: Omasium's tab model, the helper behind it, and what the view needs to draw both.
use crate::engine::HostSession;
use crate::engine_port::CefEngine;
use crate::keys;
use crate::page::PageInput;
use crate::palette::Palette;
use crate::present::{self, Surfaces, ToUi};
use crate::shell::host_protocol::{HelperExtensionEvent, HelperMessage, HelperPacket, HostCommand};
use crate::trace;
use omasium::frame_protocol::{ConsumerMessage, SurfaceKind};
use omasium::pointer::{CursorKind, PopupTracker};
use omasium::text_input::{
    EditCommand, KeyDownPlan, PageImeState, Utf16Range, plan_key_down, plan_key_up, utf16_len,
};
use omasium::{Control, Event, Input, PageBounds, RenderMode, Route, Update};
use omasium_core::{BrowserState, OpenTabOptions, Tab, TabId, WindowId};
use omasium_engine::{
    DocumentId, EngineEvent, NavigationCommit, NavigationKind, RendererExitReason, ViewId,
};
use omasium_omarchy::{AppearanceAdapter, OmarchyTheme, ThemeMode};
use rune::{Image, ImageCache, Ime, Key, KeyEvent, TextEdit, Tx, Waker};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

/// How long after start the window may take to report a GPU that imports dmabufs. The helper gives
/// up on its own after two seconds.
const GPU_WAIT: Duration = Duration::from_millis(1800);
/// How long the first pages wait for the window's real size.
const SIZE_WAIT: Duration = Duration::from_millis(500);
/// The window has shown a frame, so its layout has the compositor's size and scale.
pub static WINDOW_SHOWN: AtomicBool = AtomicBool::new(false);
const DEFAULT_FPS: u32 = 120;

/// What the page behind one CEF view last told us, beyond what the tab model keeps.
#[derive(Default)]
pub struct View {
    pub document: u64,
    pub back: bool,
    pub forward: bool,
    pub busy: bool,
    pub address: String,
    pub cursor: CursorKind,
    pub popup: PopupTracker,
    pub favicon: Option<Image>,
    pub error: Option<String>,
    pub ime: PageImeState,
}

/// The address field, opened over the page.
pub struct Omnibox {
    pub edit: TextEdit,
    pub new_tab: bool,
    /// Row picked with the arrow keys; `None` submits the typed text.
    pub picked: Option<usize>,
}

impl Omnibox {
    /// `text` comes selected, so typing replaces it.
    pub fn new(text: &str, new_tab: bool) -> Self {
        let mut edit = TextEdit::default();
        edit.insert(text);
        edit.set_selection(0, text.len());
        edit.focused = true;
        Self {
            edit,
            new_tab,
            picked: None,
        }
    }
}

pub struct Shell {
    pub core: BrowserState,
    pub window: WindowId,
    pub engine: CefEngine,
    pub views: HashMap<u64, View>,
    pub surfaces: Surfaces,
    pub page: PageInput,
    pub palette: Palette,
    pub omnibox: Option<Omnibox>,
    /// Where the address field's edits go once its panel is gone.
    pub spent_edit: TextEdit,
    pub hovered: Option<TabId>,
    pub page_focused: bool,
    pub fullscreen: bool,
    /// Why the engine isn't running, shown instead of a page.
    pub engine_error: Option<String>,
    pub mode: RenderMode,
    images: Option<ImageCache>,
    dark: bool,
    host: Option<Arc<HostSession>>,
    host_capable: bool,
    /// Counts helpers, so the end of a replaced one isn't taken for the current one's.
    generation: u64,
    started: Instant,
    tx: Sender<ToUi>,
    rx: Receiver<ToUi>,
    waker: Option<Waker>,
    pending_urls: Vec<String>,
    live: bool,
}

impl Shell {
    fn new(theme: &OmarchyTheme, live: bool) -> Self {
        let mut core = BrowserState::new();
        let window = core
            .create_window(None)
            .expect("a new state has room for a window");
        let (tx, rx) = channel();
        let engine = CefEngine::new(None, DEFAULT_FPS);
        let page = PageInput::new(engine.layout, DEFAULT_FPS);
        Self {
            core,
            window,
            engine,
            views: HashMap::new(),
            surfaces: Surfaces::new(),
            page,
            palette: Palette::new(theme),
            omnibox: None,
            spent_edit: TextEdit::default(),
            hovered: None,
            page_focused: false,
            fullscreen: false,
            engine_error: None,
            mode: RenderMode::Accelerated,
            images: None,
            dark: theme.mode == ThemeMode::Dark,
            host: None,
            host_capable: false,
            generation: 0,
            started: Instant::now(),
            tx,
            rx,
            waker: None,
            pending_urls: Vec::new(),
            live,
        }
    }

    /// A shell with no engine, for headless scenes and tests. The built-in theme keeps their
    /// pictures the same on every machine.
    pub fn headless() -> Self {
        Self::new(&OmarchyTheme::default(), false)
    }

    pub fn live(urls: Vec<String>) -> Self {
        let mut shell = Self::new(&AppearanceAdapter::discover_system(None).current(), true);
        shell.pending_urls = urls;
        if std::env::var_os("OMASIUM_RUNE_SOFTWARE").is_some_and(|v| v == "1") {
            shell.mode = RenderMode::Software;
        }
        shell
    }

    pub fn setup(&mut self, waker: Waker) {
        self.surfaces.set_waker(waker.clone());
        self.images = Some(ImageCache::new(waker.clone()));
        self.waker = Some(waker.clone());
        if !self.live {
            return;
        }
        self.page.spawn_inertia();
        watch_theme(self.tx.clone(), waker.clone());
        read_refresh_rate(self.tx.clone(), waker);
        // The helper starts alongside the window and learns the GPU's formats once it has one.
        self.start_host();
    }

    /// Opens the start pages once the window has its real size. Rune lays out first at scale 1 and
    /// a provisional size, and the helper can lose a resize that lands while it creates a browser.
    fn open_pending(&mut self, tx: &mut Tx) {
        if self.pending_urls.is_empty() {
            return;
        }
        if !WINDOW_SHOWN.load(Relaxed) && self.started.elapsed() < SIZE_WAIT {
            tx.wake_after(Duration::from_millis(4));
            return;
        }
        for url in std::mem::take(&mut self.pending_urls) {
            self.open(&url, true);
        }
    }

    fn start_host(&mut self) {
        let Some(waker) = self.waker.clone() else {
            return;
        };
        self.host = None;
        self.engine.host = None;
        self.host_capable = self.mode == RenderMode::Software;
        self.started = Instant::now();
        self.engine_error = None;
        self.generation += 1;
        let started = HostSession::start(
            self.mode,
            self.engine.fps,
            self.dark,
            self.palette.page_rgb,
            None,
            None,
            false,
        );
        match started {
            Ok((session, channels, _)) => {
                let session = Arc::new(session);
                self.engine.host = Some(session.sender());
                self.page.with(|page| page.host = Some(session.sender()));
                present::spawn_control(
                    self.generation,
                    channels.control,
                    self.surfaces.clone(),
                    self.tx.clone(),
                    waker.clone(),
                );
                if let Some(frames) = channels.frames {
                    present::spawn_frames(
                        frames,
                        Arc::downgrade(&session),
                        self.surfaces.clone(),
                        self.tx.clone(),
                        waker,
                    );
                }
                self.host = Some(session);
                trace::once("helper_spawned");
            }
            Err(error) => self.engine_error = Some(error.to_string()),
        }
    }

    /// Starts a fresh helper and loads the visible tab again; the rest wake when shown.
    pub fn restart(&mut self) {
        let affected_views: Vec<ViewId> = self.views.keys().map(|&id| ViewId::new(id)).collect();
        for view in std::mem::take(&mut self.views).into_keys() {
            self.surfaces.remove(view);
        }
        let _ = self.stop_host();
        self.start_host();
        self.engine.push_event(EngineEvent::HostCrashed {
            incarnation: 0,
            affected_views,
        });
        self.process();
        if let Some(tab) = self.active_id() {
            self.activate(tab);
        }
    }

    fn stop_host(&mut self) -> Option<Arc<HostSession>> {
        self.engine.host = None;
        self.page.with(|page| page.host = None);
        self.host.take()
    }

    /// Ends the helper and waits for its reaper, which removes the disposable profile.
    pub fn shut_down(&mut self) {
        trace::counters();
        if self.stop_host().is_none() {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(3500);
        while Instant::now() < deadline && reaper_running() {
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    // --- Tabs ---

    pub fn active_id(&self) -> Option<TabId> {
        self.core.window(self.window)?.focused_tab()
    }

    pub fn active(&self) -> Option<&Tab> {
        self.core.tab(self.active_id()?)
    }

    pub fn view_of(&self, tab: &Tab) -> Option<&View> {
        self.views.get(&tab.view_id?.raw())
    }

    pub fn tab_ids(&self) -> &[TabId] {
        self.core.window(self.window).map_or(&[], |w| &w.tabs)
    }

    pub fn folded(&self) -> bool {
        self.core.window(self.window).is_some_and(|w| w.rail_folded)
    }

    /// The address to show for a tab: where the page says it is, or where it was sent.
    pub fn address<'a>(&'a self, tab: &'a Tab) -> &'a str {
        self.view_of(tab)
            .map(|v| v.address.as_str())
            .filter(|a| !a.is_empty())
            .unwrap_or(&tab.current_url)
    }

    pub fn open(&mut self, input: &str, activate: bool) {
        let Some(route) = Route::from_address_input(input) else {
            return;
        };
        let options = OpenTabOptions {
            activate,
            ..OpenTabOptions::default()
        };
        let opened = self
            .core
            .open_tab(self.window, route.url(), options, &mut self.engine);
        self.report("open tab", opened);
        self.sync();
    }

    pub fn activate(&mut self, tab: TabId) {
        let result = self.core.activate_tab(tab, &mut self.engine);
        self.report("show tab", result);
        self.sync();
    }

    pub fn close(&mut self, tab: TabId, tx: &mut Tx) {
        let view = self.core.tab(tab).and_then(|t| t.view_id);
        let result = self.core.close_tab(tab, &mut self.engine);
        self.report("close tab", result);
        if let Some(view) = view {
            self.views.remove(&view.raw());
            self.surfaces.remove(view.raw());
        }
        if self.hovered == Some(tab) {
            self.hovered = None;
        }
        self.sync();
        self.focus_page(tx);
    }

    /// Moves `step` tabs along the rail, wrapping.
    fn cycle(&mut self, step: isize) {
        let tabs = self.tab_ids();
        let Some(at) = self
            .active_id()
            .and_then(|id| tabs.iter().position(|&t| t == id))
        else {
            return;
        };
        let next = tabs[(at as isize + step).rem_euclid(tabs.len() as isize) as usize];
        self.activate(next);
    }

    pub fn toggle_rail(&mut self) {
        let folded = !self.folded();
        let result = self.core.set_window_rail_folded(self.window, folded);
        self.report("fold rail", result);
    }

    pub fn navigate(&mut self, act: Nav) {
        let Some(tab) = self.active_id() else { return };
        // A crashed tab has no view to reload; its helper, or its view, starts over.
        if self.engine_error.is_some() {
            if act == Nav::Reload {
                self.restart();
            }
            return;
        }
        let result = match act {
            Nav::Back => self.core.go_back(tab, &mut self.engine),
            Nav::Forward => self.core.go_forward(tab, &mut self.engine),
            Nav::Reload => self.core.reload_tab(tab, &mut self.engine),
            Nav::Stop => match self.core.tab(tab).and_then(|t| t.view_id) {
                Some(view) => {
                    omasium_engine::Engine::stop_load(&mut self.engine, view).map_err(Into::into)
                }
                None => Ok(()),
            },
        };
        self.report("navigate", result);
    }

    fn report<T>(&self, what: &str, result: Result<T, omasium_core::CoreError>) {
        if let Err(error) = result {
            eprintln!("omasium-rune: {what}: {error}");
        }
    }

    /// Points page input at the visible tab.
    fn sync(&mut self) {
        let view = self.active().and_then(|t| t.view_id).map(ViewId::raw);
        let state = view.map(|id| &*self.views.entry(id).or_default());
        let (document, popup) =
            state.map_or((0, PopupTracker::default()), |v| (v.document, v.popup));
        self.page.with(|page| page.retarget(view, document, popup));
    }

    pub fn process(&mut self) {
        let result = self.core.process_engine_events(&mut self.engine);
        self.report("engine events", result);
    }

    // --- Address field ---

    pub fn open_omnibox(&mut self, new_tab: bool, tx: &mut Tx) {
        let text = match self.active() {
            Some(tab) if !new_tab => self.address(tab).to_owned(),
            _ => String::new(),
        };
        self.omnibox = Some(Omnibox::new(&text, new_tab));
        self.page.with(|page| page.stop_scroll());
        tx.focus_when_shown("address", false);
    }

    pub fn close_omnibox(&mut self, tx: &mut Tx) {
        self.omnibox = None;
        self.focus_page(tx);
    }

    /// Open tabs matching what is typed, best first.
    pub fn matches(&self) -> Vec<TabId> {
        let Some(omnibox) = &self.omnibox else {
            return Vec::new();
        };
        let query = omnibox.edit.text.trim().to_lowercase();
        let untouched = !omnibox.new_tab
            && self
                .active()
                .is_some_and(|t| self.address(t) == omnibox.edit.text);
        let mut found: Vec<(usize, TabId)> = self
            .tab_ids()
            .iter()
            .filter(|&&id| Some(id) != self.active_id())
            .filter_map(|&id| {
                let tab = self.core.tab(id)?;
                if query.is_empty() || untouched {
                    return Some((0, id));
                }
                let title = tab.title.to_lowercase();
                let host = host_of(self.address(tab)).to_lowercase();
                let rank = if host.starts_with(&query) {
                    0
                } else if title.starts_with(&query) {
                    1
                } else if title.contains(&query)
                    || self.address(tab).to_lowercase().contains(&query)
                {
                    2
                } else {
                    return None;
                };
                Some((rank, id))
            })
            .collect();
        found.sort_by_key(|&(rank, _)| rank);
        found.into_iter().map(|(_, id)| id).take(5).collect()
    }

    pub fn submit(&mut self, tx: &mut Tx) {
        let picked = self.omnibox.as_ref().and_then(|o| o.picked);
        if let Some(&tab) = picked.and_then(|i| self.matches().get(i).copied()).as_ref() {
            self.omnibox = None;
            self.activate(tab);
            return self.focus_page(tx);
        }
        let Some(omnibox) = self.omnibox.take() else {
            return;
        };
        let input = omnibox.edit.text.clone();
        match (Route::from_address_input(&input), self.active_id()) {
            (Some(route), Some(tab)) if !omnibox.new_tab => {
                if let Some(view) = self.active().and_then(|t| t.view_id)
                    && let Some(view) = self.views.get_mut(&view.raw())
                {
                    view.address = route.url().to_owned();
                    view.error = None;
                }
                let result = self.core.navigate_tab(tab, route.url(), &mut self.engine);
                self.report("navigate", result);
            }
            (Some(_), _) => self.open(&input, true),
            (None, _) => {}
        }
        self.focus_page(tx);
    }

    // --- Input ---

    pub fn focus_page(&mut self, tx: &mut Tx) {
        if self.active_id().is_some() {
            tx.focus_when_shown("page", false);
        }
    }

    pub fn page_focus(&mut self, focused: bool) {
        self.page_focused = focused;
        self.focus_view(focused);
    }

    pub fn window_focus(&mut self, focused: bool, _: &mut Tx) {
        self.focus_view(focused && self.page_focused);
        if !focused {
            self.page.with(|page| page.stop_scroll());
        }
    }

    fn focus_view(&self, focused: bool) {
        self.page.with(|page| {
            if let (Some(host), Some(view)) = (&page.host, page.view) {
                host.send_view(view, Control::Focus(focused));
            }
        });
    }

    /// Browser shortcuts, ahead of the page and the address field.
    pub fn shortcut(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        let mods = event.mods;
        let letter = match &event.key {
            Key::Command(c) => Some(c.to_ascii_lowercase()),
            Key::Text(t) => t.chars().next().map(|c| c.to_ascii_lowercase()),
            _ => None,
        };
        let ctrl = mods.ctrl && !mods.alt && !mods.logo;
        let plain = !mods.ctrl && !mods.alt && !mods.logo && !mods.shift;
        let alt = mods.alt && !mods.ctrl && !mods.logo;
        match (&event.key, letter) {
            (_, Some('l')) if ctrl && !mods.shift => self.open_omnibox(false, tx),
            (_, Some('t')) if ctrl && !mods.shift => self.open_omnibox(true, tx),
            (_, Some('w')) if ctrl && !mods.shift => match self.active_id() {
                Some(tab) => self.close(tab, tx),
                None => tx.close_window(),
            },
            (_, Some('b')) if ctrl && !mods.shift => self.toggle_rail(),
            (_, Some('r')) if ctrl => self.navigate(Nav::Reload),
            (_, Some('q')) if ctrl && !mods.shift => tx.request_quit(),
            (_, Some(d @ '1'..='9')) if ctrl && !mods.shift => {
                let tabs = self.tab_ids();
                let at = if d == '9' {
                    tabs.len().checked_sub(1)
                } else {
                    Some(d as usize - '1' as usize)
                };
                if let Some(&tab) = at.and_then(|i| tabs.get(i)) {
                    self.activate(tab);
                }
            }
            (Key::Tab, _) if ctrl => self.cycle(if mods.shift { -1 } else { 1 }),
            (Key::Left, _) if alt => self.navigate(Nav::Back),
            (Key::Right, _) if alt => self.navigate(Nav::Forward),
            (Key::BrowserBack, _) => self.navigate(Nav::Back),
            (Key::BrowserForward, _) => self.navigate(Nav::Forward),
            (Key::Function(5), _) if plain => self.navigate(Nav::Reload),
            (Key::Escape, _) if self.omnibox.is_some() => self.close_omnibox(tx),
            (Key::Down | Key::Up, _) if self.omnibox.is_some() => {
                let count = self.matches().len();
                if let Some(omnibox) = &mut self.omnibox {
                    omnibox.picked = step_pick(omnibox.picked, count, event.key == Key::Down);
                }
            }
            _ => return false,
        }
        true
    }

    /// A key for the page.
    pub fn page_key(&mut self, event: &KeyEvent, down: bool, tx: &mut Tx) -> bool {
        let Some((key, text)) = keys::name(&event.key, tx.key_base()) else {
            return false;
        };
        let mods = keys::modifiers(event.mods, down && tx.key_repeat());
        tx.live_only();
        if down && mods.control && !mods.alt && !mods.platform {
            let edit = match (key.as_str(), mods.shift) {
                ("c", false) => Some(EditCommand::Copy),
                ("x", false) => Some(EditCommand::Cut),
                ("a", false) => Some(EditCommand::SelectAll),
                ("z", false) => Some(EditCommand::Undo),
                ("z", true) | ("y", false) => Some(EditCommand::Redo),
                ("v", plain_text) => {
                    tx.read_clipboard(move |shell: &mut Shell, content, _| {
                        let text = content.text().to_owned();
                        if omasium::text_input::text_fits_message(&text) {
                            let paste = EditCommand::Paste { text, plain_text };
                            shell.page.with(|page| page.send(Input::Edit(paste)));
                        }
                    });
                    return true;
                }
                _ => None,
            };
            if let Some(edit) = edit {
                self.page.with(|page| page.send(Input::Edit(edit)));
                return true;
            }
        }
        let input = if down {
            match plan_key_down(&key, text.as_deref(), mods, false) {
                KeyDownPlan::SendKey(input) => input,
                KeyDownPlan::Ignore => return false,
            }
        } else {
            plan_key_up(&key, mods)
        };
        self.page.with(|page| {
            page.stop_scroll();
            page.send(Input::Key(input));
        });
        true
    }

    /// Text from an input method, for the page's focused field.
    pub fn ime(&mut self, ime: &Ime, _: &mut Tx) -> bool {
        if !self.page_focused || self.omnibox.is_some() {
            return false;
        }
        let Some(view) = self.active().and_then(|t| t.view_id) else {
            return false;
        };
        let Some(view) = self.views.get_mut(&view.raw()) else {
            return false;
        };
        let command = match ime {
            Ime::Preedit(text, cursor, _) => {
                if text.is_empty() && !view.ime.is_composing() {
                    return true;
                }
                let selection = cursor.map(|(from, to)| {
                    let units = |byte: usize| utf16_len(text.get(..byte).unwrap_or(text));
                    Utf16Range::new(units(from), units(to))
                });
                view.ime.replace_and_mark_text(None, text, selection)
            }
            Ime::Commit(text) => view.ime.replace_text(None, text),
            Ime::Disabled => match view.ime.cancel_composition() {
                Some(command) => command,
                None => return true,
            },
            _ => return false,
        };
        self.page.with(|page| page.send(Input::Ime(command)));
        true
    }

    /// The page's measured rectangle, in window points.
    pub fn page_laid_out(&mut self, [x, y, w, h]: [f32; 4], scale: f32) {
        let bounds = PageBounds::new(x, y, w, h);
        if w < 1.0 || h < 1.0 {
            return;
        }
        if let Some(layout) = self.engine.layout.next(bounds, scale) {
            self.engine.resize(layout);
            self.page.with(|page| page.layout = layout);
        }
    }

    // --- Messages ---

    pub fn poll(&mut self, _: f64, tx: &mut Tx) -> bool {
        if !self.live {
            return false;
        }
        self.offer_gpu(tx);
        self.open_pending(tx);
        let mut changed = false;
        while let Ok(message) = self.rx.try_recv() {
            changed = true;
            match message {
                ToUi::Packet(packet) => self.packet(*packet, tx),
                ToUi::Theme(theme) => {
                    self.palette = Palette::new(&theme);
                    self.dark = theme.mode == ThemeMode::Dark;
                    self.send(HostCommand::SetColorScheme {
                        dark: self.dark,
                        background_rgb: self.palette.page_rgb,
                    });
                }
                ToUi::Refresh(fps) => self.set_fps(fps),
                ToUi::NoDmabuf(reason) => self.fall_back(&reason),
                // A helper replaced on purpose reports its end too, after its host is gone.
                ToUi::Gone(host) if self.is_current(host) => {
                    self.stop_host();
                    self.engine_error = Some("The browser engine stopped.".into());
                }
                ToUi::Gone(_) => {}
            }
        }
        if changed {
            self.process();
            self.sync();
        }
        changed
    }

    fn is_current(&self, host: u64) -> bool {
        self.host.is_some() && self.generation == host
    }

    /// Tells the helper what Rune's GPU imports, as soon as the window has one.
    fn offer_gpu(&mut self, tx: &mut Tx) {
        if self.host_capable || self.host.is_none() {
            return;
        }
        if let Some(caps) = present::capabilities() {
            self.host_capable = true;
            trace::once("gpu_capabilities");
            if let Some(host) = &self.host {
                host.send_frame_control(&ConsumerMessage::Capabilities(caps));
            }
        } else if self.started.elapsed() > GPU_WAIT {
            self.fall_back("the window's GPU can't import dmabufs");
        } else {
            tx.wake_after(Duration::from_millis(8));
        }
    }

    fn fall_back(&mut self, reason: &str) {
        if self.mode == RenderMode::Software {
            return;
        }
        eprintln!("omasium-rune: no zero-copy frames ({reason}); drawing pages in software");
        self.mode = RenderMode::Software;
        self.restart();
    }

    fn set_fps(&mut self, fps: u32) {
        if fps == self.engine.fps {
            return;
        }
        self.engine.fps = fps;
        self.page
            .with(|page| page.interval = Duration::from_secs_f64(1.0 / f64::from(fps)));
        for &view_id in self.views.keys() {
            self.send(HostCommand::ViewControl {
                view_id,
                control: Control::SetFrameRate(fps),
            });
        }
    }

    fn send(&self, command: HostCommand) {
        if let Some(host) = &self.engine.host {
            host.send(&command);
        }
    }

    fn packet(&mut self, packet: HelperPacket, tx: &mut Tx) {
        match packet {
            HelperPacket::Core(HelperMessage::ViewEvent { view_id, event }) => {
                self.view_event(view_id, event, tx);
            }
            HelperPacket::Core(HelperMessage::ViewCreateFailed { view_id, reason }) => {
                self.views.entry(view_id).or_default().error = Some(reason);
            }
            HelperPacket::Core(HelperMessage::ViewCreated { .. }) => {}
            HelperPacket::Core(HelperMessage::ViewClosed { view_id }) => {
                self.engine.push_event(EngineEvent::ViewClosed {
                    view_id: ViewId::new(view_id),
                });
            }
            HelperPacket::Extended(event) => self.extension(event),
        }
    }

    fn extension(&mut self, event: HelperExtensionEvent) {
        match event {
            HelperExtensionEvent::FaviconUpdated { view_id, bytes, .. } => {
                if let (Some(images), Some(view)) = (&self.images, self.views.get_mut(&view_id)) {
                    view.favicon = Some(images.load(bytes));
                }
            }
            HelperExtensionEvent::BrowserChildCreated {
                opener_view_id,
                background,
                view_id,
                target,
                ..
            } => {
                let opener = self
                    .core
                    .tab_by_view(ViewId::new(opener_view_id))
                    .map(|t| t.id);
                self.engine.adopt_next(ViewId::new(view_id));
                let options = OpenTabOptions {
                    opener_tab_id: opener,
                    activate: !background,
                    ..OpenTabOptions::default()
                };
                let opened = self
                    .core
                    .open_tab(self.window, target, options, &mut self.engine);
                self.report("adopt tab", opened);
                self.views.entry(view_id).or_default();
            }
            // No permission prompt in the experiment: answer, or the page waits forever.
            HelperExtensionEvent::PermissionRequested { prompt_id, .. } => {
                self.send(HostCommand::RespondPermission {
                    prompt_id,
                    allow: false,
                    granted_media_mask: 0,
                });
            }
            _ => {}
        }
    }

    fn view_event(&mut self, view_id: u64, Event { document, kind }: Event, tx: &mut Tx) {
        let id = ViewId::new(view_id);
        // An event can trail the close of its view.
        let Some(tab) = self.core.tab_by_view(id) else {
            return;
        };
        let active = Some(tab.id) == self.active_id();
        let title = tab.title.clone();
        let view = self.views.entry(view_id).or_default();
        match kind {
            Update::Committed(route) => {
                view.document = document;
                view.address = route.url().to_owned();
                view.error = None;
                view.favicon = None;
                view.popup.clear();
                view.ime.on_document_changed(document);
                let (can_go_back, can_go_forward) = (view.back, view.forward);
                self.surfaces.clear_popup(view_id);
                self.engine
                    .push_event(EngineEvent::NavigationCommitted(NavigationCommit {
                        view_id: id,
                        document_id: DocumentId::new(document),
                        url: route.url().to_owned(),
                        title: host_of(route.url()).to_owned(),
                        kind: NavigationKind::Standard,
                        is_main_frame: true,
                        has_post_data: false,
                        can_go_back,
                        can_go_forward,
                        http_status: None,
                    }));
                trace::once("first_commit");
            }
            Update::Address(route) => view.address = route.url().to_owned(),
            Update::Title(new) => {
                if !new.is_empty() && new != title {
                    self.engine.push_event(EngineEvent::TitleChanged {
                        view_id: id,
                        document_id: DocumentId::new(document),
                        title: new,
                    });
                }
            }
            Update::Loading {
                busy,
                back,
                forward,
            } => {
                (view.busy, view.back, view.forward) = (busy, back, forward);
                self.engine.push_event(EngineEvent::LoadingStateChanged {
                    view_id: id,
                    document_id: Some(DocumentId::new(document)).filter(|d| d.raw() != 0),
                    is_loading: busy,
                });
                if !busy {
                    trace::once("first_load_done");
                }
            }
            Update::Cursor(cursor) => view.cursor = cursor,
            Update::Fullscreen(on) => {
                if active && self.fullscreen != on {
                    self.fullscreen = on;
                    tx.toggle_full_screen();
                }
            }
            Update::Failed(reason) => {
                view.error = Some(reason);
                view.busy = false;
            }
            Update::RendererExited(code) => {
                view.error = Some(format!("This page crashed (code {code})."));
                self.engine.push_event(EngineEvent::RendererExited {
                    view_id: id,
                    document_id: None,
                    reason: RendererExitReason::Crashed,
                });
            }
            Update::PopupShow { popup_id, visible } => {
                if view.popup.on_show(popup_id, visible) {
                    self.surfaces.clear_popup(view_id);
                }
            }
            Update::PopupRect { popup_id, rect } => {
                view.popup.on_rect(popup_id, rect);
            }
            Update::Selection(selection) => {
                view.ime.on_selection_changed(document, selection);
            }
            Update::CompositionRange(range) => {
                view.ime.on_composition_range_changed(document, range);
            }
            Update::TextInputState(mode) => {
                view.ime.on_text_input_mode_changed(document, mode);
            }
            Update::ClipboardText(text) => {
                if active {
                    tx.copy(text);
                }
            }
            // Paints never leave the control thread; accessibility isn't enabled.
            Update::Paint { .. }
            | Update::PopupPaint { .. }
            | Update::A11yTree(_)
            | Update::A11yLocations(_)
            | Update::A11yActionResult(_) => {}
        }
    }

    /// The popup to draw over the page, with where it goes.
    pub fn popup(&self) -> Option<(rune::NativeSurface, omasium::geometry::PopupPlacement)> {
        let view = self.active()?.view_id?.raw();
        let placement = self.page.with(|page| page.popup_placement())?;
        Some((self.surfaces.get(view, SurfaceKind::Popup), placement))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Nav {
    Back,
    Forward,
    Reload,
    Stop,
}

fn step_pick(picked: Option<usize>, count: usize, down: bool) -> Option<usize> {
    match (picked, down) {
        (None, true) => (count > 0).then_some(0),
        (None, false) => count.checked_sub(1),
        (Some(i), true) => (i + 1 < count).then_some(i + 1),
        (Some(i), false) => i.checked_sub(1),
    }
}

/// The host shown for an address, without `www.`.
pub fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    host.strip_prefix("www.").unwrap_or(host)
}

fn watch_theme(tx: Sender<ToUi>, waker: Waker) {
    std::thread::Builder::new()
        .name("rune-theme".into())
        .spawn(move || {
            let adapter = AppearanceAdapter::discover_system(None);
            let Ok(watch) = adapter.watch() else { return };
            while let Ok(theme) = watch.updates().recv_blocking() {
                if tx.send(ToUi::Theme(Box::new(theme))).is_err() {
                    break;
                }
                waker();
            }
        })
        .expect("spawn theme thread");
}

/// Rune exposes no refresh rate, so ask the compositor once. Elsewhere the default stands.
fn read_refresh_rate(tx: Sender<ToUi>, waker: Waker) {
    std::thread::spawn(move || {
        let output = std::process::Command::new("hyprctl")
            .args(["monitors", "-j"])
            .output()
            .ok()?;
        let monitors: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
        let rate =
            monitors.as_array()?.iter().find(|m| m["focused"] == true)?["refreshRate"].as_f64()?;
        let fps = (rate.round() as u32).clamp(30, omasium::MAX_FRAME_RATE);
        tx.send(ToUi::Refresh(fps)).ok()?;
        waker();
        Some(())
    });
}

/// Whether the thread that ends the helper is still at it (thread names keep 15 bytes).
fn reaper_running() -> bool {
    std::fs::read_dir("/proc/self/task").is_ok_and(|tasks| {
        tasks.flatten().any(|task| {
            std::fs::read_to_string(task.path().join("comm"))
                .is_ok_and(|name| name.starts_with("omasium-cef-rea"))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_of_strips_scheme_credentials_and_path() {
        assert_eq!(host_of("https://www.example.com/a?b"), "example.com");
        assert_eq!(host_of("https://user@evil.test/#x"), "evil.test");
        assert_eq!(host_of("omasium://journal/"), "journal");
        assert_eq!(host_of("localhost:3000"), "localhost:3000");
    }

    #[test]
    fn arrows_walk_the_matches_and_return_to_the_field() {
        assert_eq!(step_pick(None, 2, true), Some(0));
        assert_eq!(step_pick(Some(0), 2, true), Some(1));
        assert_eq!(step_pick(Some(1), 2, true), None);
        assert_eq!(step_pick(None, 2, false), Some(1));
        assert_eq!(step_pick(Some(0), 2, false), None);
        assert_eq!(step_pick(None, 0, true), None);
    }
}

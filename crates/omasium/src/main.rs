mod a11y_view;
mod adapter;
mod engine;
mod page_input;
mod shell;
mod theme;
mod web;

use std::collections::BTreeMap;
use std::time::Instant;

use gpui::{
    AnyElement, App, Bounds, Context, Entity, FocusHandle, Focusable, FontWeight, KeyBinding,
    KeyDownEvent, Modifiers, ModifiersChangedEvent, Role, Task, Window, WindowBounds,
    WindowOptions, actions, canvas, div, prelude::*, px, rgb, size,
};
use gpui_base::input::{InputAccessibility, InputEvent, InputState};
use omasium::diagnostics::{
    CHECK_FRAMES_USAGE, CheckFramesOptions, FrameMode, ReportInputs, build_report,
    cef_to_vk_format_name, evaluate_case, format_summary, parse_modifier, skipped_case,
};
use omasium::gpu_surface::{
    GpuSurfaceToken, create_synthetic_checkerboard_surface, to_consumer_capabilities,
};
use omasium::pointer::PointerButton;
use omasium::{Control, RenderMode, Route, frame_rate_from_interval};
use omasium_core::{PinId, RailEntry, TabId};
use omasium_engine::ViewId;

use page_input::PageInput;
use shell::cef_engine::{Page, ShellController, open_default_store};
use shell::layout::PanelPresentation;
use shell::origin::tab_display_label;
use shell::panel::render_right_panel;
use shell::rail::render_left_rail;
use shell::shortcuts::{HELD_CTRL_HINT_DELAY, HeldCtrlHints, HeldCtrlTransition};
use shell::topbar::render_top_bar;
use shell::views::{
    ArchiveScope, OverlayKind, ShellChromeState, render_mru_switcher, render_overlay,
};
use theme::Theme;
use web::{LiveHost, TabSurface};

actions!(
    omasium,
    [
        FocusAddress,
        Cancel,
        Quit,
        NewTab,
        CloseTab,
        ReopenTab,
        Back,
        Forward,
        Reload,
        PageTab,
        PageBackTab,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        ToggleRail,
        ToggleRightPanel,
        ToggleArchive,
        ToggleTabOverview,
        TogglePalette,
        ToggleDialog,
        ToggleBookmark,
        ToggleFullscreen,
        PrevTab,
        NextTab,
        MruNextTab,
        MruPrevTab,
        SelectTab1,
        SelectTab2,
        SelectTab3,
        SelectTab4,
        SelectTab5,
        SelectTab6,
        SelectTab7,
        SelectTab8,
        SelectTab9
    ]
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RenderPreference {
    Auto,
    Software,
    Accelerated,
}

struct SyntheticSurfaceState {
    token: Option<GpuSurfaceToken>,
    device_generation: u64,
    size: (u32, u32),
    overlay_visible: bool,
    error: Option<String>,
}

pub(crate) struct Shell {
    controller: ShellController,
    render_preference: RenderPreference,
    focus: FocusHandle,
    dialog_close_focus: FocusHandle,
    address: Entity<InputState>,
    address_editing: bool,
    page_input: Entity<PageInput>,
    invalid: bool,
    engine: Option<String>,
    chrome: ShellChromeState,
    held_ctrl: HeldCtrlHints,
    ctrl_hint_task: Option<Task<()>>,
    host: Option<LiveHost>,
    views: BTreeMap<ViewId, TabSurface>,
    bound_input_view: Option<ViewId>,
    last_disconnect_error: Option<String>,
    synthetic_surface: Option<SyntheticSurfaceState>,
}

impl Shell {
    pub(crate) fn effective_render_mode(&self) -> RenderMode {
        match self.render_preference {
            RenderPreference::Software => RenderMode::Software,
            RenderPreference::Accelerated => RenderMode::Accelerated,
            RenderPreference::Auto => {
                let has_wayland =
                    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|display| !display.is_empty());
                let supports_dmabuf =
                    gpui_renderer_wgpu::active_surface_registry().is_some_and(|registry| {
                        to_consumer_capabilities(&registry.capabilities()).supports_dmabuf_import()
                    });
                if has_wayland && supports_dmabuf {
                    RenderMode::Accelerated
                } else {
                    RenderMode::Software
                }
            }
        }
    }

    fn new(
        page: Page,
        allow_restore: bool,
        render_preference: RenderPreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let dialog_close_focus = cx.focus_handle();
        focus.focus(window, cx);
        let page_input = cx.new(|cx| PageInput::new(window.is_window_active(), cx));
        let store = open_default_store();
        let (controller, initial_effects) =
            ShellController::new_restoring_or_default(page, store, allow_restore);
        let initial_address = controller
            .active_tab()
            .map(|t| t.current_url.clone())
            .unwrap_or_else(|| "omasium://start".to_owned());

        let address = cx.new(|cx| {
            let mut field = InputState::new(window, cx).default_value(initial_address);
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput)).with_label(Some("Address".into())),
            );
            field
        });

        cx.subscribe_in(
            &address,
            window,
            |this, input, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::PressEnter { .. } => {
                        let value = input.read(cx).value();
                        if let Some(page) = Page::resolve(&value) {
                            this.address_editing = false;
                            this.chrome.fullscreen_bar_revealed = false;
                            this.navigate_to(page, window, cx);
                        } else {
                            this.invalid = true;
                        }
                    }
                    InputEvent::Change => this.invalid = false,
                    InputEvent::Focus => {
                        this.address_editing = true;
                        this.suspend_page_interaction(window, cx);
                        this.page_input
                            .update(cx, |p, cx| p.suspend_for_address(cx));
                    }
                    InputEvent::Blur => {
                        this.address_editing = false;
                        this.chrome.fullscreen_bar_revealed = false;
                        this.restore_address(window, cx);
                        this.page_input.update(cx, |p, cx| {
                            let _ = p.resume_from_address(window, cx);
                        });
                    }
                }
                cx.notify();
            },
        )
        .detach();

        cx.observe_window_activation(window, |this, window, cx| {
            let active = window.is_window_active();
            if !active {
                this.suspend_page_interaction(window, cx);
                this.cancel_held_ctrl_hints(cx);
                this.controller.cancel_mru();
            }
            this.page_input
                .update(cx, |p, cx| p.set_window_active(active, cx));
        })
        .detach();
        cx.observe_window_bounds(window, |_, _, cx| cx.notify())
            .detach();
        cx.observe_window_display(window, |this, window, cx| {
            this.sync_display_frame_rate(window, cx);
        })
        .detach();
        cx.observe_window_visibility(window, |this, visibility, _, _| {
            this.set_window_visible(visibility != gpui::WindowVisibility::Hidden);
        })
        .detach();
        cx.on_app_quit(|this, _| {
            this.controller.save_session_snapshot();
            this.host.take();
            this.synthetic_surface.take();
            async {}
        })
        .detach();

        let mut shell = Self {
            controller,
            render_preference,
            focus,
            dialog_close_focus,
            address,
            address_editing: false,
            page_input,
            invalid: false,
            engine: None,
            chrome: ShellChromeState::default(),
            held_ctrl: HeldCtrlHints::new(),
            ctrl_hint_task: None,
            host: None,
            views: BTreeMap::new(),
            bound_input_view: None,
            last_disconnect_error: None,
            synthetic_surface: None,
        };
        shell.apply_engine_effects(initial_effects, window, cx);
        shell.sync_active_native_page(window, cx);
        shell.focus_page(window, cx);
        shell
    }

    fn load_details(&mut self, cx: &mut Context<Self>) {
        if self.controller.active_page() != Page::About || self.engine.is_some() {
            return;
        }
        self.engine = Some("Checking…".into());
        cx.spawn(async move |this, cx| {
            let version = cx.background_spawn(async { engine::version() }).await;
            let _ = this.update(cx, |shell, cx| {
                shell.engine = Some(version);
                cx.notify();
            });
        })
        .detach();
    }

    fn clear_synthetic_surface(&mut self, window: &mut Window) {
        if let Some(mut state) = self.synthetic_surface.take()
            && let Some(token) = state.token.take()
        {
            let _ = window.drop_image(token.image());
        }
    }

    fn sync_active_native_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active_page = self.controller.active_page();
        if active_page != Page::SurfaceTest {
            self.clear_synthetic_surface(window);
        } else if self.synthetic_surface.is_none() {
            self.synthetic_surface = Some(SyntheticSurfaceState {
                token: None,
                device_generation: 0,
                size: (0, 0),
                overlay_visible: true,
                error: None,
            });
        }
        if active_page == Page::About {
            self.load_details(cx);
        }
        self.sync_window_title(window);
    }

    pub(crate) fn editing(&self, window: &Window, cx: &App) -> bool {
        self.address_editing || self.address.focus_handle(cx).is_focused(window)
    }

    pub(crate) fn restore_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.invalid = false;
        let address = self.committed_address().to_owned();
        self.address
            .update(cx, |input, cx| input.set_value(address, window, cx));
    }

    pub(crate) fn begin_address_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.controller.cancel_mru();
        self.chrome.overlay = None;
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_address(cx));
        if self.chrome.fullscreen {
            // Reveal the fixed 30 px top bar cleanly without leaving fullscreen.
            self.chrome.fullscreen_bar_revealed = true;
        }
        self.address_editing = true;
        let current = self.committed_address().to_owned();
        self.address.update(cx, |input, cx| {
            input.set_value(current, window, cx);
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        cx.notify();
    }

    fn focus_address(&mut self, _: &FocusAddress, window: &mut Window, cx: &mut Context<Self>) {
        self.begin_address_edit(window, cx);
    }

    fn cancel_held_ctrl_hints(&mut self, cx: &mut Context<Self>) {
        self.ctrl_hint_task = None;
        if self.held_ctrl.cancel_or_hide() {
            cx.notify();
        }
    }

    fn handle_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let m = event.modifiers;

        // Commit frozen Ctrl+Tab MRU cycle cleanly when Ctrl is released.
        if !m.control
            && self.controller.mru_cycle().is_some()
            && let Ok(effects) = self.controller.commit_mru()
        {
            self.apply_engine_effects(effects, window, cx);
            self.sync_active_native_page(window, cx);
            self.focus_page(window, cx);
            cx.notify();
        }

        // Suppress held-Ctrl index badges while editing text or inside a modal/MRU cycle.
        if self.editing(window, cx)
            || self.chrome.overlay.is_some()
            || self.controller.mru_cycle().is_some()
        {
            self.cancel_held_ctrl_hints(cx);
            return;
        }

        match self.held_ctrl.on_modifiers_changed(
            m.control,
            m.shift,
            m.alt,
            m.platform,
            Instant::now(),
        ) {
            HeldCtrlTransition::NoChange => {}
            HeldCtrlTransition::Hide => {
                self.ctrl_hint_task = None;
                cx.notify();
            }
            HeldCtrlTransition::StartTimer(generation) => {
                self.ctrl_hint_task = Some(cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor().timer(HELD_CTRL_HINT_DELAY).await;
                    let _ = this.update(cx, |shell, cx| {
                        if shell.held_ctrl.on_timer_fired(generation, Instant::now()) {
                            cx.notify();
                        }
                    });
                }));
            }
        }
    }

    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        if self.controller.mru_cycle().is_some() {
            self.controller.cancel_mru();
            cx.notify();
            return;
        }
        if self.chrome.overlay.is_some() {
            self.dismiss_overlay(None, window, cx);
            return;
        }
        if self.editing(window, cx) {
            self.address_editing = false;
            self.chrome.fullscreen_bar_revealed = false;
            self.restore_address(window, cx);
            if self.active_view().is_some() {
                let restored = self
                    .page_input
                    .update(cx, |p, cx| p.resume_from_address(window, cx));
                if !restored {
                    self.focus_page(window, cx);
                }
            } else {
                self.focus.focus(window, cx);
            }
            cx.notify();
            return;
        }
        let layout = self.chrome_layout(window);
        if layout.right_panel_presentation == PanelPresentation::Overlay {
            self.chrome.right_panel_open = false;
            cx.notify();
            return;
        }
        if layout.rail_presentation == PanelPresentation::Overlay {
            self.controller.set_rail_folded(true);
            cx.notify();
            return;
        }
        if self.chrome.fullscreen {
            self.toggle_fullscreen(window, cx);
            return;
        }
        self.cancel_page_capture();
        self.send_active(Control::DismissPopup);
        if self.active_view().is_some() {
            cx.propagate();
            return;
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn quit_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.controller.save_session_snapshot();
        self.shutdown_all_views(window, cx);
        self.clear_synthetic_surface(window);
        window.remove_window();
    }

    pub(crate) fn navigate_to(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.chrome.overlay = None;
        self.address_editing = false;
        self.chrome.fullscreen_bar_revealed = false;
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.navigate_active(page) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.controller.save_session_snapshot();
        self.restore_address(window, cx);
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn navigate_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.chrome.overlay = None;
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.go_back_active() {
            self.apply_engine_effects(effects, window, cx);
        }
        self.restore_address(window, cx);
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn navigate_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.chrome.overlay = None;
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.go_forward_active() {
            self.apply_engine_effects(effects, window, cx);
        }
        self.restore_address(window, cx);
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn reload_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.chrome.overlay = None;
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.reload_active() {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.restore_address(window, cx);
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn open_new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.chrome.overlay = None;
        self.suspend_page_interaction(window, cx);
        let opener = self.controller.active_tab_id();
        if let Ok((_, effects)) = self.controller.open_new_tab(Page::Start, opener, true) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.controller.save_session_snapshot();
        // Immediately select the address bar so the user can type a URL or search right away.
        self.begin_address_edit(window, cx);
    }

    pub(crate) fn activate_tab_by_id(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.controller.cancel_mru();
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.activate_tab(tab_id) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.controller.save_session_snapshot();
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn activate_pin(
        &mut self,
        pin_id: PinId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.controller.cancel_mru();
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.activate_rail_entry(RailEntry::Pin(pin_id)) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.controller.save_session_snapshot();
        self.focus_page(window, cx);
        cx.notify();
    }

    fn activate_rail_slot(&mut self, slot: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.controller.cancel_mru();
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.activate_rail_slot(slot) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.controller.save_session_snapshot();
        self.focus_page(window, cx);
        cx.notify();
    }

    fn step_rail_tab(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.controller.cancel_mru();
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.step_rail_tab(forward) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.controller.save_session_snapshot();
        self.focus_page(window, cx);
        cx.notify();
    }

    fn step_mru(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        if self.controller.begin_or_step_mru(forward).is_some() {
            cx.notify();
        }
    }

    pub(crate) fn close_tab_by_id(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.controller.cancel_mru();
        self.suspend_page_interaction(window, cx);
        match self.controller.close_tab(tab_id) {
            Ok((next_tab, effects)) => {
                self.apply_engine_effects(effects, window, cx);
                if next_tab.is_none() && self.controller.tab_count() == 0 {
                    self.quit_window(window, cx);
                    return;
                }
                self.sync_active_native_page(window, cx);
                self.controller.save_session_snapshot();
                self.focus_page(window, cx);
                cx.notify();
            }
            Err(_) => {
                if self.controller.tab_count() == 0 {
                    self.quit_window(window, cx);
                }
            }
        }
    }

    fn close_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(active_id) = self.controller.active_tab_id() {
            self.close_tab_by_id(active_id, window, cx);
        } else {
            self.quit_window(window, cx);
        }
    }

    fn reopen_closed_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.chrome.overlay = None;
        self.suspend_page_interaction(window, cx);
        if let Ok(Some((_, effects))) = self.controller.reopen_closed_tab() {
            self.apply_engine_effects(effects, window, cx);
            self.sync_active_native_page(window, cx);
            self.controller.save_session_snapshot();
            self.focus_page(window, cx);
            cx.notify();
        }
    }

    pub(crate) fn toggle_rail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.controller.toggle_rail_folded();
        self.controller.save_session_snapshot();
        self.suspend_page_interaction(window, cx);
        cx.notify();
    }

    pub(crate) fn toggle_right_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.chrome.right_panel_open = !self.chrome.right_panel_open;
        self.suspend_page_interaction(window, cx);
        cx.notify();
    }

    pub(crate) fn toggle_pin_active(&mut self, cx: &mut Context<Self>) {
        let _ = self.controller.toggle_pin_active();
        self.controller.save_session_snapshot();
        cx.notify();
    }

    pub(crate) fn toggle_bookmark_active(&mut self, cx: &mut Context<Self>) {
        let _ = self.controller.toggle_bookmark_active();
        cx.notify();
    }

    pub(crate) fn set_archive_scope(&mut self, scope: ArchiveScope, cx: &mut Context<Self>) {
        self.chrome.archive_scope = scope;
        cx.notify();
    }

    pub(crate) fn open_overlay(
        &mut self,
        kind: OverlayKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.controller.cancel_mru();
        if self.chrome.overlay == Some(kind) {
            self.dismiss_overlay(None, window, cx);
            return;
        }
        self.address_editing = false;
        self.chrome.open_overlay(kind);
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_overlay(cx));
        if kind == OverlayKind::Dialog {
            self.dialog_close_focus.focus(window, cx);
        } else {
            self.focus.focus(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn dismiss_overlay(
        &mut self,
        button: Option<PointerButton>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chrome.overlay.take().is_none() {
            return;
        }
        if let (Some(btn), Some(view)) = (button, self.active_view_mut()) {
            view.suppress_pointer_until_release(btn);
        }
        if self.active_view().is_some() {
            if !self
                .page_input
                .update(cx, |p, cx| p.resume_from_overlay(window, cx))
            {
                self.focus_page(window, cx);
            }
        } else {
            self.focus.focus(window, cx);
        }
        cx.notify();
    }

    fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.chrome.fullscreen = !self.chrome.fullscreen;
        self.chrome.fullscreen_bar_revealed = false;
        self.suspend_page_interaction(window, cx);
        if window.is_fullscreen() != self.chrome.fullscreen {
            window.toggle_fullscreen();
        }
        cx.notify();
    }

    fn details(&self, theme: &Theme, window: &Window, cx: &App) -> impl IntoElement + use<> {
        let viewport = window.viewport_size();
        let renderer = window.gpu_specs().map_or_else(
            || "Unavailable".to_string(),
            |gpu| {
                let backend = if gpu.is_software_emulated {
                    "Software"
                } else {
                    "GPU"
                };
                let mut name = gpu.device_name.as_str();
                if viewport.width < px(32. * theme.size)
                    && let Some((device, _)) = name.split_once(" (")
                {
                    name = device;
                }
                format!("{backend} · {name}")
            },
        );
        let gpu_surface = gpui_renderer_wgpu::active_surface_registry().map_or_else(
            || "Unavailable · no wgpu registry".to_string(),
            |registry| {
                let caps = to_consumer_capabilities(&registry.capabilities());
                if caps.supports_dmabuf_import() {
                    let count = caps
                        .supported_bgra8_modifiers
                        .iter()
                        .filter(|m| m.plane_count == 1 && m.sampled_importable)
                        .count();
                    let sync_note = if caps.has_external_semaphore_fd {
                        "sync-fd GPU wait"
                    } else {
                        "sync-fd via off-UI poll (wgpu-hal lacks VK_KHR_external_semaphore_fd)"
                    };
                    format!("DMA-BUF single-plane BGRA8 ({count} modifiers · {sync_note})")
                } else {
                    format!(
                        "Unavailable · {}",
                        caps.unavailable_reason()
                            .unwrap_or_else(|| "unsupported".into())
                    )
                }
            },
        );
        let hz = frame_rate_from_interval(window.refresh_interval(cx));
        let rows = [
            ("Engine", self.engine.clone().unwrap_or_default()),
            ("GPUI", renderer),
            ("GPU Surface", gpu_surface),
            (
                "Window",
                format!(
                    "{} × {} · {}× · {hz} Hz",
                    u32::from(viewport.width),
                    u32::from(viewport.height),
                    window.scale_factor()
                ),
            ),
            ("Typeface", format!("{} · {} px", theme.font, theme.size)),
        ];
        div()
            .flex()
            .flex_col()
            .gap(px(7.))
            .mt(px(18.))
            .children(rows.map(|(label, value)| {
                div()
                    .flex()
                    .gap(px(12.))
                    .child(
                        div()
                            .w(px(6. * theme.size))
                            .flex_none()
                            .text_color(rgb(theme.secondary))
                            .child(label),
                    )
                    .child(div().flex_1().min_w_0().child(value))
            }))
    }

    fn render_surface_test_viewport(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let layout = self.chrome_layout(window);
        let scale = window.scale_factor().max(1.0);
        let target_w = ((layout.page_bounds.width * scale).round() as u32).max(64);
        let target_h =
            (((layout.page_bounds.height - 34.0).max(64.0) * scale).round() as u32).max(64);

        let mut counters_text = String::from("No wgpu registry");
        if let Some(state) = &mut self.synthetic_surface {
            if let Some(registry) = gpui_renderer_wgpu::active_surface_registry() {
                let device_gen = registry.device_generation();
                if state.token.is_none()
                    || state.device_generation != device_gen
                    || state.size != (target_w, target_h)
                {
                    if let Some(old) = state.token.take() {
                        let _ = window.drop_image(old.image());
                    }
                    match create_synthetic_checkerboard_surface(
                        &registry,
                        target_w,
                        target_h,
                        (32.0 * scale).round().max(16.0) as u32,
                        [0.10, 0.45, 0.34, 1.0],
                        [0.16, 0.22, 0.32, 1.0],
                    ) {
                        Ok(token) => {
                            state.token = Some(token);
                            state.device_generation = device_gen;
                            state.size = (target_w, target_h);
                            state.error = None;
                            let counters = registry.counters();
                            eprintln!(
                                "omasium: surface-test · checkerboard {target_w}×{target_h} cpu_upload_bytes={}",
                                counters.cpu_upload_bytes
                            );
                        }
                        Err(err) => {
                            state.error = Some(err);
                        }
                    }
                }
                let counters = registry.counters();
                counters_text = format!(
                    "cpu_upload_bytes={} · frames_submitted={} · gpu_completions={}",
                    counters.cpu_upload_bytes, counters.frames_submitted, counters.gpu_completions
                );
            } else {
                state.error = Some("GPUI wgpu external surface registry unavailable".into());
            }
        }

        let state = self.synthetic_surface.as_ref().unwrap();
        let token_image = state.token.as_ref().map(GpuSurfaceToken::image);
        let overlay_visible = state.overlay_visible;
        let error = state.error.clone();

        let subbar = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .w_full()
            .h(px(34.))
            .px(px(12.))
            .border_b_1()
            .border_color(rgb(theme.border))
            .child(div().child("omasium://surface-test · Synthetic GPU Checkerboard"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .id("toggle-overlay")
                            .role(Role::Button)
                            .cursor_pointer()
                            .text_color(rgb(theme.accent))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(s) = &mut this.synthetic_surface {
                                    s.overlay_visible = !s.overlay_visible;
                                    cx.notify();
                                }
                            }))
                            .child(if overlay_visible {
                                "Hide overlay"
                            } else {
                                "Show overlay"
                            }),
                    )
                    .child(
                        div()
                            .id("back-start")
                            .role(Role::Button)
                            .cursor_pointer()
                            .text_color(rgb(theme.secondary))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.navigate_to(Page::Start, window, cx)
                            }))
                            .child("Start"),
                    ),
            );

        div()
            .id("surface-test-viewport")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .flex()
            .flex_col()
            .child(subbar)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .map(|area| {
                        if let Some(error) = error {
                            area.flex().items_center().justify_center().child(error)
                        } else {
                            area.child(
                                canvas(
                                    |_, _, _| (),
                                    move |bounds, _, window, _| {
                                        if let Some(image) = token_image {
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
                    })
                    .when(overlay_visible, |area| {
                        area.child(
                            div()
                                .id("gpu-surface-overlay")
                                .absolute()
                                .top(px(36.))
                                .left(px(36.))
                                .p(px(16.))
                                .bg(rgb(theme.background))
                                .border_1()
                                .border_color(rgb(theme.accent))
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child("GPUI Overlay Above GPU Surface"),
                                )
                                .child(div().text_color(rgb(theme.secondary)).child(counters_text)),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_native_start_or_about(
        &self,
        page: &Page,
        theme: &Theme,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let font = theme.size;
        let compact = window.viewport_size().width < px(37. * font);
        let short = *page == Page::About && window.viewport_size().height < px(27. * font);
        let (target, link_label) = match page {
            Page::Start => (Page::About, "Window details"),
            Page::About => (Page::Start, "Start page"),
            _ => unreachable!(),
        };
        let recent = self.controller.recent_visits(6);

        let prompt = div()
            .id("start-url-prompt")
            .role(Role::Button)
            .aria_label("Focus address bar")
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .w_full()
            .py(px(font * 0.85))
            .px(px(font))
            .rounded(px(6.))
            .bg(rgb(theme.field))
            .border_1()
            .border_color(rgb(theme.border))
            .cursor_text()
            .hover(|s| s.border_color(rgb(theme.accent)))
            .on_click(cx.listener(|this, _, window, cx| this.begin_address_edit(window, cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(div().text_color(rgb(theme.accent)).child("›"))
                    .child(
                        div()
                            .text_color(rgb(theme.secondary))
                            .child("Enter URL or search…"),
                    ),
            )
            .when(!compact, |bar| {
                bar.child(div().text_color(rgb(theme.secondary)).child("Ctrl L"))
            });

        let link =
            div()
                .id("page-link")
                .role(Role::Link)
                .aria_label(link_label)
                .focusable()
                .tab_stop(true)
                .focus_visible(|style| style.underline())
                .cursor_pointer()
                .text_color(rgb(theme.accent))
                .hover(|style| style.underline())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.navigate_to(target.clone(), window, cx)
                }))
                .child(link_label);

        let content =
            div()
                .w_full()
                .max_w(px(font * 42.))
                .flex()
                .flex_col()
                .flex_none()
                .when(!short, |content| content.child(heading(theme)))
                .child(prompt)
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .justify_between()
                        .gap_x(px(12.))
                        .gap_y(px(4.))
                        .mt(px(10.))
                        .child(
                            div()
                                .text_color(rgb(theme.secondary))
                                .child("Ctrl T new tab · Ctrl Shift B rail · Ctrl K palette"),
                        )
                        .child(link),
                )
                .when(engine::installed(), |content| {
                    content.child(
                        div()
                            .id("journal")
                            .role(Role::Link)
                            .mt(px(12.))
                            .cursor_pointer()
                            .text_color(rgb(theme.accent))
                            .hover(|style| style.underline())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.navigate_to(Page::Web(Route::Journal), window, cx)
                            }))
                            .child("Read the journal →"),
                    )
                })
                .when(*page == Page::Start && !recent.is_empty(), |content| {
                    content.child(
                        div()
                            .mt(px(20.))
                            .pt(px(12.))
                            .border_t_1()
                            .border_color(rgb(theme.border))
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px((font - 1.5).max(11.)))
                                    .text_color(rgb(theme.secondary))
                                    .child("Recent"),
                            )
                            .children(recent.into_iter().enumerate().map(
                                |(i, (url, title, host))| {
                                    let label = tab_display_label(&title, &url);
                                    div()
                                        .id(("start-recent", i))
                                        .role(Role::Link)
                                        .px(px(8.))
                                        .py(px(5.))
                                        .rounded(px(4.))
                                        .bg(rgb(theme.field))
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(10.))
                                        .hover(|s| s.bg(rgb(theme.selection)))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.navigate_to(
                                                Page::from_stored_url(&url),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(div().flex_1().min_w_0().truncate().child(label))
                                        .child(
                                            div()
                                                .flex_none()
                                                .text_size(px(11.))
                                                .text_color(rgb(theme.secondary))
                                                .child(host),
                                        )
                                },
                            )),
                    )
                })
                .when(*page == Page::About, |el| {
                    el.child(self.details(theme, window, cx))
                });

        div()
            .id("native-page")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_y_scroll()
            .child(
                div()
                    .min_h_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .p(px(16.))
                    .child(content),
            )
            .into_any_element()
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<Theme>().clone();
        let layout = self.chrome_layout(window);
        let editing = self.editing(window, cx);
        let active_page = self.controller.active_page();
        let committed_url = self.committed_address().to_owned();
        let workspace_label = self.controller.workspace_chip_label();
        let rail_open = !self.controller.rail_folded();
        let has_note = self.controller.active_has_note();
        let busy = self.active_busy();
        let palette_open = self.chrome.overlay == Some(OverlayKind::Palette);
        let (doc_id, a11y_nodes) = self.active_a11y_snapshot();

        let viewport_content = if self.active_view().is_some() || self.active_view_error().is_some()
        {
            self.render_active_web_viewport(&theme, window, cx)
        } else {
            match active_page {
                Page::SurfaceTest => self.render_surface_test_viewport(&theme, window, cx),
                Page::Start | Page::About => {
                    self.render_native_start_or_about(&active_page, &theme, window, cx)
                }
                Page::Web(_) => self.render_active_web_viewport(&theme, window, cx),
            }
        };

        let right_panel_info = if layout.right_panel_presentation != PanelPresentation::Closed {
            Some(self.active_right_panel_info())
        } else {
            None
        };

        let workspace = div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_row()
            .when(
                layout.rail_presentation == PanelPresentation::Docked,
                |row| {
                    row.child(render_left_rail(
                        &self.controller,
                        PanelPresentation::Docked,
                        self.held_ctrl.is_visible(),
                        self.chrome.overlay,
                        &theme,
                        cx,
                    ))
                },
            )
            .child(viewport_content)
            .when(
                layout.right_panel_presentation == PanelPresentation::Docked,
                |row| {
                    row.child(render_right_panel(
                        right_panel_info.clone().expect("panel info built"),
                        PanelPresentation::Docked,
                        &theme,
                        cx,
                    ))
                },
            )
            // Narrow-tile overlay panels (0 px page reflow).
            .when(
                layout.rail_presentation == PanelPresentation::Overlay,
                |row| {
                    row.child(render_left_rail(
                        &self.controller,
                        PanelPresentation::Overlay,
                        self.held_ctrl.is_visible(),
                        self.chrome.overlay,
                        &theme,
                        cx,
                    ))
                },
            )
            .when(
                layout.right_panel_presentation == PanelPresentation::Overlay,
                |row| {
                    row.child(render_right_panel(
                        right_panel_info.expect("panel info built"),
                        PanelPresentation::Overlay,
                        &theme,
                        cx,
                    ))
                },
            );

        div()
            .id("omasium-shell")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .key_context("Browser")
            .font_family(theme.font.clone())
            .text_size(px(theme.size.max(13.)))
            .text_color(rgb(theme.foreground))
            .bg(rgb(theme.background))
            .on_modifiers_changed(cx.listener(Self::handle_modifiers_changed))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let Some(kind) = this.chrome.overlay else {
                    return;
                };
                let key = &event.keystroke;
                if key.modifiers != Modifiers::default() {
                    return;
                }
                match key.key.as_str() {
                    "up" | "down" if kind == OverlayKind::Palette => {
                        this.chrome.step_palette(key.key == "up");
                        cx.notify();
                    }
                    "enter" => {
                        this.dismiss_overlay(None, window, cx);
                        if kind == OverlayKind::Palette {
                            this.navigate_to(
                                Page::Web(this.chrome.palette_selection()),
                                window,
                                cx,
                            );
                        }
                    }
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .on_action(cx.listener(Self::focus_address))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(|this, _: &Quit, window, cx| this.quit_window(window, cx)))
            .on_action(cx.listener(|this, _: &NewTab, window, cx| this.open_new_tab(window, cx)))
            .on_action(
                cx.listener(|this, _: &CloseTab, window, cx| this.close_active_tab(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ReopenTab, window, cx| this.reopen_closed_tab(window, cx)),
            )
            .on_action(cx.listener(|this, _: &Back, window, cx| this.navigate_back(window, cx)))
            .on_action(
                cx.listener(|this, _: &Forward, window, cx| this.navigate_forward(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &Reload, window, cx| this.reload_active_tab(window, cx)),
            )
            .on_action(cx.listener(|this, _: &PageTab, window, cx| this.tab(false, window, cx)))
            .on_action(cx.listener(|this, _: &PageBackTab, window, cx| this.tab(true, window, cx)))
            .on_action(cx.listener(|this, _: &ZoomIn, _, _| this.zoom(Some(0.5))))
            .on_action(cx.listener(|this, _: &ZoomOut, _, _| this.zoom(Some(-0.5))))
            .on_action(cx.listener(|this, _: &ZoomReset, _, _| this.zoom(None)))
            .on_action(cx.listener(|this, _: &ToggleRail, window, cx| this.toggle_rail(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleRightPanel, window, cx| {
                this.toggle_right_panel(window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleArchive, window, cx| {
                this.open_overlay(OverlayKind::Archive, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleTabOverview, window, cx| {
                this.open_overlay(OverlayKind::TabOverview, window, cx)
            }))
            .on_action(cx.listener(|this, _: &TogglePalette, window, cx| {
                this.open_overlay(OverlayKind::Palette, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleDialog, window, cx| {
                this.open_overlay(OverlayKind::Dialog, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ToggleBookmark, _, cx| this.toggle_bookmark_active(cx)),
            )
            .on_action(cx.listener(|this, _: &ToggleFullscreen, window, cx| {
                this.toggle_fullscreen(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &PrevTab, window, cx| this.step_rail_tab(false, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &NextTab, window, cx| this.step_rail_tab(true, window, cx)),
            )
            .on_action(cx.listener(|this, _: &MruNextTab, _, cx| this.step_mru(true, cx)))
            .on_action(cx.listener(|this, _: &MruPrevTab, _, cx| this.step_mru(false, cx)))
            .on_action(cx.listener(|this, _: &SelectTab1, window, cx| {
                this.activate_rail_slot(1, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab2, window, cx| {
                this.activate_rail_slot(2, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab3, window, cx| {
                this.activate_rail_slot(3, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab4, window, cx| {
                this.activate_rail_slot(4, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab5, window, cx| {
                this.activate_rail_slot(5, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab6, window, cx| {
                this.activate_rail_slot(6, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab7, window, cx| {
                this.activate_rail_slot(7, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab8, window, cx| {
                this.activate_rail_slot(8, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab9, window, cx| {
                this.activate_rail_slot(9, window, cx)
            }))
            .when(layout.top_bar_visible, |root| {
                root.child(render_top_bar(
                    &committed_url,
                    &workspace_label,
                    &self.address,
                    rail_open,
                    self.chrome.right_panel_open,
                    has_note,
                    editing,
                    self.invalid,
                    busy,
                    palette_open,
                    &theme,
                    cx,
                ))
            })
            .child(workspace)
            .when_some(
                render_mru_switcher(&self.controller, &theme),
                |root, mru| root.child(mru),
            )
            .when_some(self.chrome.overlay, |root, kind| {
                root.child(render_overlay(
                    kind,
                    &self.chrome,
                    &self.controller,
                    &committed_url,
                    doc_id,
                    a11y_nodes,
                    &self.dialog_close_focus,
                    &theme,
                    cx,
                ))
            })
            .into_any_element()
    }
}

fn heading(theme: &Theme) -> impl IntoElement + use<> {
    div()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(11.))
        .mb(px(24.))
        .child(emblem(theme))
        .child(
            div()
                .text_size(px(theme.size * 2.4))
                .font_weight(FontWeight::SEMIBOLD)
                .child("omasium"),
        )
}

fn emblem(theme: &Theme) -> impl IntoElement + use<> {
    let edge = theme.size * 2.6;
    div()
        .size(px(edge))
        .rounded_full()
        .border_color(rgb(theme.accent))
        .border(px(edge * 0.12))
        .flex()
        .justify_center()
        .items_center()
        .child(
            div()
                .size(px(edge * 0.32))
                .rounded_full()
                .bg(rgb(theme.sun)),
        )
}

fn run_check_frames(raw_args: Vec<std::ffi::OsString>) -> i32 {
    let mut args = Vec::with_capacity(raw_args.len());
    for arg in raw_args {
        let Some(text) = arg.to_str() else {
            eprintln!("omasium: --check-frames arguments must be valid UTF-8");
            return 2;
        };
        args.push(text.to_owned());
    }

    let opts = match CheckFramesOptions::parse(&args) {
        Ok(opts) => opts,
        Err(error) => {
            eprintln!("omasium: {error}\n\n{CHECK_FRAMES_USAGE}");
            return 2;
        }
    };
    if opts.help {
        println!("{CHECK_FRAMES_USAGE}");
        return 0;
    }

    if !engine::installed() {
        eprintln!("omasium: build the engine helper with `cargo build --locked --features cef`");
        return 1;
    }

    let env_info = adapter::host_environment();
    let initial_adapter = adapter::probe_vulkan(&[]);
    let accelerated_skip_reason = if !env_info.wayland_display_present {
        Some(
            "no Wayland display (offscreen helper runs with --ozone-platform=headless --disable-gpu)"
                .to_owned(),
        )
    } else if !initial_adapter.has_hardware_gpu() {
        let detail = initial_adapter
            .reason
            .as_deref()
            .unwrap_or("no hardware Vulkan adapter accessible");
        Some(format!("no hardware GPU access ({detail})"))
    } else {
        None
    };

    let mut engine_banner = None;
    let mut raw_cases = Vec::new();
    let mut modifier_targets: Vec<(&'static str, u64)> = Vec::new();

    for request in opts.requests() {
        if request.mode == FrameMode::Accelerated
            && let Some(reason) = &accelerated_skip_reason
        {
            raw_cases.push((request, None, Some(reason.clone())));
            continue;
        }
        match engine::run_frame_case(&request) {
            Ok((obs, banner)) => {
                if engine_banner.is_none() {
                    engine_banner = banner;
                }
                if let Some(frame) = &obs.frame
                    && let Some(hex) = frame.modifier.as_deref()
                    && let Some(modifier) = parse_modifier(hex)
                    && let Some(format) = cef_to_vk_format_name(&frame.format)
                {
                    modifier_targets.push((format, modifier));
                }
                raw_cases.push((request, Some(obs), None));
            }
            Err(error) => {
                eprintln!("omasium: {error}");
                return 1;
            }
        }
    }

    if engine_banner.is_none() {
        let ver = engine::version();
        if ver.starts_with("Chromium ") {
            engine_banner = Some(ver);
        }
    }

    let final_adapter = if modifier_targets.is_empty() {
        initial_adapter
    } else {
        adapter::probe_vulkan(&modifier_targets)
    };

    let cases = raw_cases
        .into_iter()
        .map(|(request, obs, skip)| match (obs, skip) {
            (Some(obs), _) => evaluate_case(request, obs, &final_adapter),
            (None, Some(reason)) => skipped_case(request, reason),
            (None, None) => unreachable!(),
        })
        .collect();

    let report = build_report(
        engine_banner,
        ReportInputs::current(),
        env_info,
        final_adapter,
        cases,
    );

    let json = match serde_json::to_string_pretty(&report) {
        Ok(json) => json,
        Err(error) => {
            eprintln!("omasium: failed to serialize frame diagnostics: {error}");
            return 1;
        }
    };

    let saved_path = if let Some(path) = &opts.output {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            eprintln!(
                "omasium: failed to create output directory {}: {error}",
                parent.display()
            );
            return 1;
        }
        if let Err(error) = std::fs::write(path, format!("{json}\n")) {
            eprintln!("omasium: failed to write {}: {error}", path.display());
            return 1;
        }
        Some(path.display().to_string())
    } else {
        None
    };

    if opts.json_stdout {
        println!("{json}");
    } else {
        print!("{}", format_summary(&report, saved_path.as_deref()));
    }

    i32::from(report.summary.assertion_counts.fail > 0)
}

fn parse_render_preference_env() -> RenderPreference {
    match std::env::var("OMASIUM_RENDER_MODE").ok().as_deref() {
        Some("accelerated") => RenderPreference::Accelerated,
        Some("software") => RenderPreference::Software,
        _ => RenderPreference::Auto,
    }
}

fn main() {
    let usage = "Usage: omasium [--software | --accelerated] [URL | omasium://journal/ | omasium://draft/ | omasium://geometry/ | omasium://controls/ | omasium://start | omasium://about | omasium://surface-test | --check-engine | --check-fixture | --check-frames | --check-surface]";
    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if raw_args.first().map(|a| a.as_os_str()) == Some(std::ffi::OsStr::new("--check-frames")) {
        std::process::exit(run_check_frames(raw_args[1..].to_vec()));
    }
    let mut render_preference = parse_render_preference_env();
    let mut positional = Vec::new();
    for arg in raw_args {
        if arg == "--help" || arg == "-h" {
            println!("{usage}");
            return;
        } else if arg == "--accelerated" {
            render_preference = RenderPreference::Accelerated;
        } else if arg == "--software" {
            render_preference = RenderPreference::Software;
        } else {
            positional.push(arg);
        }
    }
    let (page, allow_restore) = match positional.as_slice() {
        [] if engine::installed() => (Some(Page::Web(Route::Journal)), true),
        [] => (Some(Page::Start), true),
        [arg] if arg == "--check-engine" || arg == "--check-fixture" => {
            if let Err(error) = engine::check(arg == "--check-fixture") {
                eprintln!("omasium: {error}");
                std::process::exit(1);
            }
            return;
        }
        [arg] if arg == "--check-surface" => {
            match omasium::surface_check::run_synthetic_checkerboard_check() {
                Ok(report) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).unwrap_or_default()
                    );
                    return;
                }
                Err(error) => {
                    eprintln!("omasium: surface check failed: {error}");
                    std::process::exit(1);
                }
            }
        }
        [address] => (
            address
                .to_str()
                .filter(|s| !s.starts_with('-'))
                .and_then(Page::resolve),
            false,
        ),
        _ => (None, false),
    };
    let Some(page) = page else {
        eprintln!("{usage}");
        std::process::exit(2);
    };
    gpui_platform::application().run(move |cx: &mut App| {
        if cx.graphical_environment().is_none() {
            eprintln!("omasium: open the window from a Wayland session");
            std::process::exit(1);
        }
        gpui_base::init(cx);
        theme::init(cx);
        // Note: `ctrl-space` is deliberately left unbound for Wayland IME (Mozc).
        cx.bind_keys([
            KeyBinding::new("ctrl-l", FocusAddress, None),
            KeyBinding::new("ctrl-t", NewTab, None),
            KeyBinding::new("ctrl-w", CloseTab, None),
            KeyBinding::new("ctrl-shift-t", ReopenTab, None),
            KeyBinding::new("ctrl-q", Quit, None),
            KeyBinding::new("escape", Cancel, None),
            KeyBinding::new("alt-left", Back, Some("Browser")),
            KeyBinding::new("alt-right", Forward, Some("Browser")),
            KeyBinding::new("tab", PageTab, Some("Browser")),
            KeyBinding::new("shift-tab", PageBackTab, Some("Browser")),
            KeyBinding::new("ctrl-r", Reload, Some("Browser")),
            KeyBinding::new("f5", Reload, Some("Browser")),
            KeyBinding::new("ctrl-=", ZoomIn, Some("Browser")),
            KeyBinding::new("ctrl-+", ZoomIn, Some("Browser")),
            KeyBinding::new("ctrl--", ZoomOut, Some("Browser")),
            KeyBinding::new("ctrl-0", ZoomReset, Some("Browser")),
            KeyBinding::new("ctrl-shift-b", ToggleRail, Some("Browser")),
            KeyBinding::new("ctrl-b", ToggleRail, Some("Browser")),
            KeyBinding::new("ctrl-alt-b", ToggleRightPanel, Some("Browser")),
            KeyBinding::new("ctrl-shift-.", ToggleRightPanel, Some("Browser")),
            KeyBinding::new("ctrl-shift->", ToggleRightPanel, Some("Browser")),
            KeyBinding::new("ctrl-shift-i", ToggleRightPanel, Some("Browser")),
            KeyBinding::new("ctrl-h", ToggleArchive, Some("Browser")),
            KeyBinding::new("ctrl-shift-a", ToggleTabOverview, Some("Browser")),
            KeyBinding::new("ctrl-k", TogglePalette, Some("Browser")),
            KeyBinding::new("ctrl-shift-d", ToggleDialog, Some("Browser")),
            KeyBinding::new("ctrl-d", ToggleBookmark, Some("Browser")),
            KeyBinding::new("f11", ToggleFullscreen, Some("Browser")),
            KeyBinding::new("ctrl-pageup", PrevTab, Some("Browser")),
            KeyBinding::new("ctrl-pagedown", NextTab, Some("Browser")),
            KeyBinding::new("ctrl-tab", MruNextTab, Some("Browser")),
            KeyBinding::new("ctrl-shift-tab", MruPrevTab, Some("Browser")),
            KeyBinding::new("ctrl-1", SelectTab1, Some("Browser")),
            KeyBinding::new("ctrl-2", SelectTab2, Some("Browser")),
            KeyBinding::new("ctrl-3", SelectTab3, Some("Browser")),
            KeyBinding::new("ctrl-4", SelectTab4, Some("Browser")),
            KeyBinding::new("ctrl-5", SelectTab5, Some("Browser")),
            KeyBinding::new("ctrl-6", SelectTab6, Some("Browser")),
            KeyBinding::new("ctrl-7", SelectTab7, Some("Browser")),
            KeyBinding::new("ctrl-8", SelectTab8, Some("Browser")),
            KeyBinding::new("ctrl-9", SelectTab9, Some("Browser")),
        ]);
        page_input::bind_page_keys(cx);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let options = WindowOptions {
            app_id: Some("omasium".into()),
            titlebar: None,
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1160.), px(720.)),
                cx,
            ))),
            window_min_size: Some(size(px(320.), px(280.))),
            ..Default::default()
        };
        let opening = cx.open_window(options, move |window, cx| {
            window.set_window_title("omasium");
            let shell = cx.new(|cx| Shell::new(page, allow_restore, render_preference, window, cx));
            cx.new(|cx| gpui_base::Root::new(shell, window, cx))
        });
        cx.spawn(async move |_| {
            if let Err(error) = opening.await {
                eprintln!("omasium: cannot open window: {error:#}");
                std::process::exit(1);
            }
        })
        .detach();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_resolve_local_pages_web_urls_and_search_while_blocking_unsafe_schemes() {
        for page in [
            Page::Start,
            Page::About,
            Page::SurfaceTest,
            Page::Web(Route::Journal),
            Page::Web(Route::Draft),
            Page::Web(Route::Geometry),
            Page::Web(Route::Controls),
        ] {
            assert_eq!(Page::resolve(page.address()), Some(page));
        }
        assert_eq!(Page::resolve("  omasium://about "), Some(Page::About));
        assert_eq!(
            Page::resolve("https://example.com"),
            Some(Page::Web(Route::Web("https://example.com".into())))
        );
        assert_eq!(
            Page::resolve("google.com"),
            Some(Page::Web(Route::Web("https://google.com".into())))
        );
        assert_eq!(
            Page::resolve("google"),
            Some(Page::Web(Route::Web(
                "https://www.google.com/search?q=google".into()
            )))
        );
        for other in [
            "",
            "omasium://about/extra",
            "omasium://draft//",
            "file:///",
            "javascript:alert(1)",
            "data:text/html,hi",
        ] {
            assert_eq!(Page::resolve(other), None);
        }
    }
}

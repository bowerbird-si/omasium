mod a11y_view;
mod adapter;
mod engine;
mod overlay;
mod page_input;
mod theme;
mod web;
use omasium::diagnostics::{
    CHECK_FRAMES_USAGE, CheckFramesOptions, FrameMode, ReportInputs, build_report,
    cef_to_vk_format_name, evaluate_case, format_summary, parse_modifier, skipped_case,
};
use omasium::gpu_surface::{
    GpuSurfaceToken, create_synthetic_checkerboard_surface, to_consumer_capabilities,
};
use omasium::{Control, RenderMode, Route, frame_rate_from_interval};
use overlay::ChromeState;
use page_input::PageInput;
use web::Live;

use gpui::{
    App, Bounds, Context, Entity, FocusHandle, Focusable, KeyBinding, Role, Window, WindowBounds,
    WindowOptions, actions, canvas, div, prelude::*, px, rgb, size,
};
use gpui_base::input::{Input, InputAccessibility, InputEvent, InputState};
use theme::Theme;

actions!(
    omasium,
    [
        FocusAddress,
        Cancel,
        Close,
        Back,
        Forward,
        Reload,
        PageTab,
        PageBackTab,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        ToggleRail,
        ToggleInspector,
        TogglePalette,
        ToggleDialog,
        ToggleFullscreen
    ]
);

/// Built-in browser pages plus navigable local (`omasium://`) and web (`http(s)://`) documents.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Start,
    About,
    SurfaceTest,
    Web(Route),
}

impl Page {
    fn address(&self) -> &str {
        match self {
            Self::Start => "omasium://start",
            Self::About => "omasium://about",
            Self::SurfaceTest => "omasium://surface-test",
            Self::Web(route) => route.url(),
        }
    }

    fn resolve(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        for builtin in [Self::Start, Self::About, Self::SurfaceTest] {
            let address = builtin.address();
            if trimmed == address || address.strip_suffix('/') == Some(trimmed) {
                return Some(builtin);
            }
        }
        Route::from_address_input(trimmed).map(Self::Web)
    }
}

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

struct Shell {
    page: Page,
    render_preference: RenderPreference,
    focus: FocusHandle,
    dialog_close_focus: FocusHandle,
    address: Entity<InputState>,
    page_input: Entity<PageInput>,
    invalid: bool,
    engine: Option<String>,
    chrome: ChromeState,
    live: Option<Live>,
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
        render_preference: RenderPreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let dialog_close_focus = cx.focus_handle();
        focus.focus(window, cx);
        let page_input = cx.new(|cx| PageInput::new(window.is_window_active(), cx));
        let address = cx.new(|cx| {
            let mut field = InputState::new(window, cx).default_value(page.address().to_owned());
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
                            this.show(page, window, cx);
                        } else {
                            this.invalid = true;
                        }
                    }
                    InputEvent::Change => this.invalid = false,
                    InputEvent::Focus => {
                        this.suspend_page_interaction(window, cx);
                        this.page_input
                            .update(cx, |p, cx| p.suspend_for_address(cx));
                    }
                    InputEvent::Blur => {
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
            this.set_view_visible(visibility != gpui::WindowVisibility::Hidden);
        })
        .detach();
        cx.on_app_quit(|this, _| {
            this.live.take();
            this.synthetic_surface.take();
            async {}
        })
        .detach();

        let mut shell = Self {
            page: page.clone(),
            render_preference,
            focus,
            dialog_close_focus,
            address,
            page_input,
            invalid: false,
            engine: None,
            chrome: ChromeState::default(),
            live: None,
            synthetic_surface: None,
        };
        shell.show(page, window, cx);
        shell
    }

    fn load_details(&mut self, cx: &mut Context<Self>) {
        if self.page != Page::About || self.engine.is_some() {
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

    fn show(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.chrome.overlay = None;
        if page != Page::SurfaceTest {
            self.clear_synthetic_surface(window);
        }
        if let Page::Web(route) = page {
            if self.live.as_ref().is_some_and(|l| l.connected()) {
                self.send(Control::Navigate(route));
            } else {
                self.page = Page::Web(route.clone());
                self.start_browser(route, window, cx);
            }
            self.restore_address(window, cx);
            self.focus_page(window, cx);
        } else {
            self.close_browser(window, cx);
            let is_surface_test = page == Page::SurfaceTest;
            self.page = page;
            window.set_window_title(if is_surface_test {
                "GPU Surface Test — omasium"
            } else {
                "omasium"
            });
            if is_surface_test && self.synthetic_surface.is_none() {
                self.synthetic_surface = Some(SyntheticSurfaceState {
                    token: None,
                    device_generation: 0,
                    size: (0, 0),
                    overlay_visible: true,
                    error: None,
                });
            }
            self.load_details(cx);
            self.restore_address(window, cx);
            self.focus.focus(window, cx);
        }
        cx.notify();
    }

    fn editing(&self, window: &Window, cx: &App) -> bool {
        self.address.focus_handle(cx).is_focused(window)
    }

    fn restore_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.invalid = false;
        let address = self.committed_address().to_owned();
        self.address
            .update(cx, |input, cx| input.set_value(address, window, cx));
    }

    fn focus_address(&mut self, _: &FocusAddress, window: &mut Window, cx: &mut Context<Self>) {
        self.page_input
            .update(cx, |p, cx| p.suspend_for_address(cx));
        self.chrome.overlay = None;
        if self.chrome.fullscreen {
            self.chrome.fullscreen = false;
            if window.is_fullscreen() {
                window.toggle_fullscreen();
            }
        }
        self.address.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
    }

    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.chrome.overlay.is_some() {
            self.dismiss_overlay(None, window, cx);
            return;
        }
        if self.chrome.fullscreen {
            self.toggle_fullscreen(window, cx);
            return;
        }
        self.cancel_page_capture();
        self.send(Control::DismissPopup);
        if self.live.is_some() && !self.editing(window, cx) {
            cx.propagate();
            return;
        }
        self.restore_address(window, cx);
        if self.live.is_some() {
            let restored = self
                .page_input
                .update(cx, |p, cx| p.resume_from_address(window, cx));
            if !restored {
                self.focus.focus(window, cx);
            }
        } else {
            self.focus.focus(window, cx);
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
                // Leave out driver details when they crowd out the other rows.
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
    fn render_surface_test(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let viewport = window.viewport_size();
        let scale = window.scale_factor().max(1.0);
        let target_w = ((f32::from(viewport.width) * scale).round() as u32).max(64);
        let target_h =
            (((f32::from(viewport.height) - 42.0).max(64.0) * scale).round() as u32).max(64);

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

        let bar =
            div()
                .flex()
                .flex_none()
                .items_center()
                .justify_between()
                .w_full()
                .h(px(42.))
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
                                    this.show(Page::Start, window, cx)
                                }))
                                .child("Start"),
                        ),
                );

        div()
            .id("surface-test-root")
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .key_context("Omasium")
            .font_family(theme.font.clone())
            .text_size(px(theme.size.max(13.)))
            .text_color(rgb(theme.foreground))
            .bg(rgb(theme.background))
            .on_action(cx.listener(Self::focus_address))
            .on_action(cx.listener(Self::cancel))
            .on_action(|_: &Close, window, _| window.remove_window())
            .child(bar)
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
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child("GPUI Overlay Above GPU Surface"),
                                )
                                .child(div().text_color(rgb(theme.secondary)).child(counters_text)),
                        )
                    }),
            )
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<Theme>().clone();
        if self.live.is_some() {
            return self.render_browser(&theme, window, cx).into_any_element();
        }
        if self.page == Page::SurfaceTest {
            return self
                .render_surface_test(&theme, window, cx)
                .into_any_element();
        }
        let editing = self.editing(window, cx);
        let font = theme.size;
        let compact = window.viewport_size().width < px(37. * font);
        let short = self.page == Page::About && window.viewport_size().height < px(27. * font);
        let (target, link) = match self.page {
            Page::Start => (Page::About, "Window details"),
            Page::About => (Page::Start, "Start page"),
            Page::SurfaceTest | Page::Web(_) => unreachable!(),
        };
        let status = if self.invalid {
            if compact {
                "Unsupported address"
            } else {
                "Enter an https:// URL, domain, or search"
            }
        } else if editing {
            if compact {
                "Esc to cancel"
            } else {
                "Enter to open · Esc to cancel"
            }
        } else {
            "Enter URL or search"
        };

        let field = div()
            .flex()
            .items_center()
            .gap(px(10.))
            .w_full()
            .py(px(font * 0.9))
            .px(px(font))
            .bg(rgb(theme.field))
            .border_1()
            .border_color(rgb(if editing { theme.accent } else { theme.border }))
            .child(div().text_color(rgb(theme.accent)).child("›"))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(font + 2.))
                    .child(Input::new(&self.address)),
            )
            .when(!compact, |bar| {
                bar.child(div().text_color(rgb(theme.secondary)).child(if editing {
                    "↵"
                } else {
                    "Ctrl L"
                }))
            });

        let link = div()
            .id("page-link")
            .role(Role::Link)
            .aria_label(link)
            .focusable()
            .tab_stop(true)
            .focus_visible(|style| style.underline())
            .cursor_pointer()
            .text_color(rgb(theme.accent))
            .hover(|style| style.underline())
            .on_click(cx.listener(move |this, _, window, cx| this.show(target.clone(), window, cx)))
            .child(link);
        let hint = div()
            .text_color(rgb(if self.invalid {
                theme.foreground
            } else {
                theme.secondary
            }))
            .child(status);

        let content = div()
            .w_full()
            .max_w(px(font * 42.))
            .flex()
            .flex_col()
            .flex_none()
            .when(!short, |content| content.child(heading(&theme)))
            .child(field)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_between()
                    .gap_x(px(12.))
                    .gap_y(px(4.))
                    .mt(px(10.))
                    .child(hint)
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
                            this.show(Page::Web(Route::Journal), window, cx)
                        }))
                        .child("Read the journal →"),
                )
            })
            .when(self.page == Page::About, |el| {
                el.child(self.details(&theme, window, cx))
            });

        div()
            .id("page")
            .track_focus(&self.focus)
            .key_context("Omasium")
            .on_action(cx.listener(Self::focus_address))
            .on_action(cx.listener(Self::cancel))
            .on_action(|_: &Close, window, _| window.remove_window())
            .size_full()
            .overflow_y_scroll()
            .font_family(theme.font.clone())
            .text_size(px(font))
            .text_color(rgb(theme.foreground))
            .bg(rgb(theme.background))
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
                .font_weight(gpui::FontWeight::SEMIBOLD)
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
    let page = match positional.as_slice() {
        [] if engine::installed() => Some(Page::Web(Route::Journal)),
        [] => Some(Page::Start),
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
        [address] => address
            .to_str()
            .filter(|s| !s.starts_with('-'))
            .and_then(Page::resolve),
        _ => None,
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
        cx.bind_keys([
            KeyBinding::new("ctrl-l", FocusAddress, None),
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
            KeyBinding::new("ctrl-b", ToggleRail, Some("Browser")),
            KeyBinding::new("ctrl-shift-i", ToggleInspector, Some("Browser")),
            KeyBinding::new("ctrl-k", TogglePalette, Some("Browser")),
            KeyBinding::new("ctrl-shift-d", ToggleDialog, Some("Browser")),
            KeyBinding::new("f11", ToggleFullscreen, Some("Browser")),
            KeyBinding::new("escape", Cancel, None),
            KeyBinding::new("ctrl-q", Close, None),
            KeyBinding::new("ctrl-w", Close, None),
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
                size(px(960.), px(640.)),
                cx,
            ))),
            window_min_size: Some(size(px(320.), px(280.))),
            ..Default::default()
        };
        let opening = cx.open_window(options, move |window, cx| {
            window.set_window_title("omasium");
            let shell = cx.new(|cx| Shell::new(page, render_preference, window, cx));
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

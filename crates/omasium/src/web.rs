//! Browser-owned navigation, measured page geometry, selectable software or
//! accelerated single-plane GPU surface presentation, layered CEF popup
//! composition, cursor updates and top-down pointer routing. View code never
//! touches Vulkan handles or raw descriptors.
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gpui::accesskit::Action as A11yActionKind;
use gpui::{
    Bounds, ContentMask, Context, CursorStyle, DispatchPhase, HitboxBehavior, KeyDownEvent,
    KeyUpEvent, Modifiers, MouseDownEvent, MouseExitEvent, MouseMoveEvent, MouseUpEvent,
    PinchEvent, Pixels, RenderImage, Role, ScrollDelta, ScrollEvent, Task, TouchPhase, Window,
    canvas, div, point, prelude::*, px, rgb, size,
};
use gpui_base::input::Input as Address;
use omasium::accessibility::{A11yAction, A11yNodeKey};
use omasium::frame_protocol::{
    ConsumerMessage, DocumentId, FramePublication, GeometryRevision, POPUP_POOL_GEN_OFFSET,
    PoolRebuildReason, ProducerMessage, SessionId, SurfaceKind,
};
use omasium::geometry::{PageBounds, PageGeometry};
use omasium::gpu_surface::{
    AcceleratedStatus, GpuFrameConsumer, GpuSurfaceToken, OwnedFrameConsumer,
};
use omasium::pointer::{
    CursorKind, FLAG_ALT, FLAG_COMMAND, FLAG_CONTROL, FLAG_SHIFT, GestureKind, GesturePhase,
    KineticNext, KineticScroller, KineticWheelEvent, PointerButton, PointerEventOut, PointerRouter,
    PopupTracker, RoutingContext, ScrollUnits, WheelInput,
};
use omasium::{
    Control, Input, PageLayout, RenderMode, Route, ScaleMode, Update, frame_rate_from_interval,
    is_incomplete_bgra,
};

use super::a11y_view::PageA11yBridge;
use super::overlay::{self, INSPECTOR_WIDTH, OverlayKind, RAIL_WIDTH, pointer_button};
use super::{
    Back, Close, Forward, Page, Reload, Shell, Theme, ToggleDialog, ToggleFullscreen,
    ToggleInspector, TogglePalette, ToggleRail, ZoomIn, ZoomOut, ZoomReset, engine,
};

use super::page_input::{
    self, PAGE_KEY_CONTEXT, PageCopy, PageCut, PagePaste, PagePastePlain, PageRedo, PageSelectAll,
    PageUndo,
};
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

    fn accept_gpu_frame(
        &mut self,
        document: u64,
        layout_revision: u64,
        width: u32,
        height: u32,
    ) -> bool {
        if document == 0
            || document != self.document
            || layout_revision != self.layout.revision
            || self.error.is_some()
        {
            return false;
        }
        let scale_mode = self
            .layout
            .classify_paint(width, height)
            .unwrap_or(ScaleMode::Exact);
        self.presented = Some(FrameMeta {
            document,
            layout_revision,
            scale: self.layout.scale,
            scale_mode,
            width,
            height,
        });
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
const BAR: f32 = 42.;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

fn initial_bounds(window: &Window, chrome: overlay::ChromeState) -> PageBounds {
    let win = window.viewport_size();
    let top = if chrome.fullscreen { 0. } else { BAR };
    let left = if !chrome.fullscreen && chrome.rail_open {
        RAIL_WIDTH
    } else {
        0.
    };
    let right = if !chrome.fullscreen && chrome.inspector_open {
        INSPECTOR_WIDTH
    } else {
        0.
    };
    PageBounds::new(
        left,
        top,
        (f32::from(win.width) - left - right).max(1.),
        (f32::from(win.height) - top).max(1.),
    )
}

fn page_bounds_from_gpui(bounds: Bounds<Pixels>) -> PageBounds {
    PageBounds::new(
        f32::from(bounds.origin.x),
        f32::from(bounds.origin.y),
        f32::from(bounds.size.width),
        f32::from(bounds.size.height),
    )
}

fn gpui_bounds(bounds: PageBounds) -> Bounds<Pixels> {
    Bounds::new(
        point(px(bounds.x), px(bounds.y)),
        size(px(bounds.width), px(bounds.height)),
    )
}

fn gpui_cursor(kind: CursorKind) -> CursorStyle {
    match kind {
        CursorKind::Default => CursorStyle::Arrow,
        CursorKind::Pointer => CursorStyle::PointingHand,
        CursorKind::Text => CursorStyle::IBeam,
        CursorKind::VerticalText => CursorStyle::IBeamCursorForVerticalLayout,
        CursorKind::Crosshair => CursorStyle::Crosshair,
        CursorKind::Grab => CursorStyle::OpenHand,
        CursorKind::Grabbing => CursorStyle::ClosedHand,
        CursorKind::ResizeW => CursorStyle::ResizeLeft,
        CursorKind::ResizeE => CursorStyle::ResizeRight,
        CursorKind::ResizeEW => CursorStyle::ResizeLeftRight,
        CursorKind::ResizeN => CursorStyle::ResizeUp,
        CursorKind::ResizeS => CursorStyle::ResizeDown,
        CursorKind::ResizeNS => CursorStyle::ResizeUpDown,
        CursorKind::ResizeNWSE => CursorStyle::ResizeUpLeftDownRight,
        CursorKind::ResizeNESW => CursorStyle::ResizeUpRightDownLeft,
        CursorKind::ResizeCol => CursorStyle::ResizeColumn,
        CursorKind::ResizeRow => CursorStyle::ResizeRow,
        CursorKind::NotAllowed => CursorStyle::OperationNotAllowed,
        CursorKind::Alias => CursorStyle::DragLink,
        CursorKind::Copy => CursorStyle::DragCopy,
        CursorKind::ContextMenu => CursorStyle::ContextualMenu,
    }
}

fn touch_phase(phase: TouchPhase) -> GesturePhase {
    match phase {
        TouchPhase::Started => GesturePhase::Began,
        TouchPhase::Moved => GesturePhase::Changed,
        TouchPhase::Ended => GesturePhase::Ended,
        TouchPhase::Cancelled => GesturePhase::Cancelled,
    }
}

pub(super) struct Live {
    session: Option<engine::Session>,
    // Dropping these tasks disconnects stale control and frame notifications
    // before a replacement helper can start numbering documents from one.
    listener: Option<Task<()>>,
    frame_listener: Option<Task<()>>,
    release_listener: Option<Task<()>>,
    mode: RenderMode,
    target_fps: u32,
    surface: SurfaceState,
    image: Option<Arc<RenderImage>>,
    gpu_consumer: Option<OwnedFrameConsumer>,
    gpu_token: Option<GpuSurfaceToken>,
    // Retains the previous same-document GPU frame across resize ticks so GPUI
    // clips it smoothly until the new geometry's first frame arrives; cleared
    // immediately on navigation commit, error, device loss, or close.
    retained_gpu_token: Option<GpuSurfaceToken>,
    popup_gpu_consumer: Option<OwnedFrameConsumer>,
    popup_gpu_token: Option<GpuSurfaceToken>,
    // Holds at most one FrameReady whose document > live.document when the
    // separate frame socket slightly beats Update::Committed on the control
    // socket; never presented before commit.
    pending_future_frame: Option<FramePublication>,
    accelerated_unavailable: Option<(String, Vec<String>)>,
    logged_revision: u64,
    logged_fallback_revision: u64,
    popup: PopupTracker,
    popup_image: Option<Arc<RenderImage>>,
    cursor: CursorKind,
    pointer: PointerRouter,
    kinetic: KineticScroller,
    scroll_inertia_task: Option<Task<()>>,
    pinch_scale: f32,
    title: String,
    busy: bool,
    back: bool,
    forward: bool,
    started: Instant,
    a11y: PageA11yBridge,
}

impl Live {
    pub fn connected(&self) -> bool {
        self.session.is_some()
    }

    pub fn geometry(&self) -> PageGeometry {
        self.surface.layout
    }

    fn set_image(&mut self, next: Option<Arc<RenderImage>>, window: &mut Window) {
        if let Some(old) = std::mem::replace(&mut self.image, next) {
            let _ = window.drop_image(old);
        }
    }

    fn set_gpu_token(&mut self, next: Option<GpuSurfaceToken>, window: &mut Window) {
        if let Some(old) = std::mem::replace(&mut self.gpu_token, next) {
            let _ = window.drop_image(old.image());
        }
    }

    fn set_retained_gpu_token(&mut self, next: Option<GpuSurfaceToken>, window: &mut Window) {
        if let Some(old) = std::mem::replace(&mut self.retained_gpu_token, next) {
            let _ = window.drop_image(old.image());
        }
    }

    fn set_popup_gpu_token(&mut self, next: Option<GpuSurfaceToken>, window: &mut Window) {
        if let Some(old) = std::mem::replace(&mut self.popup_gpu_token, next) {
            let _ = window.drop_image(old.image());
        }
    }

    fn clear_surface(&mut self, window: &mut Window) {
        self.surface.presented = None;
        self.release_pending_future_frame();
        self.set_image(None, window);
        self.set_gpu_token(None, window);
        self.set_retained_gpu_token(None, window);
    }

    fn release_pending_future_frame(&mut self) {
        if let Some(frame) = self.pending_future_frame.take()
            && let Some(session) = &self.session
        {
            session.send_frame_control(&ConsumerMessage::SlotReleased {
                session: frame.session,
                pool: frame.pool,
                slot: frame.slot,
                sequence: frame.sequence,
            });
        }
    }

    fn flush_frame_control(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        if let Some(consumer) = &mut self.gpu_consumer {
            let messages = consumer.drain_outgoing();
            for msg in &messages {
                if matches!(
                    msg,
                    ConsumerMessage::RequestPoolRebuild {
                        reason: PoolRebuildReason::DeviceLost,
                        ..
                    }
                ) {
                    let caps = consumer.capabilities();
                    session.send_frame_control(&ConsumerMessage::Capabilities(caps));
                }
                session.send_frame_control(msg);
            }
        }
        if let Some(popup_consumer) = &mut self.popup_gpu_consumer {
            for msg in &popup_consumer.drain_outgoing() {
                session.send_frame_control(msg);
            }
        }
    }

    fn set_popup_image(&mut self, next: Option<Arc<RenderImage>>, window: &mut Window) {
        if let Some(old) = std::mem::replace(&mut self.popup_image, next) {
            let _ = window.drop_image(old);
        }
    }

    fn clear_popup(&mut self, window: &mut Window) {
        self.popup.clear();
        self.set_popup_image(None, window);
        self.set_popup_gpu_token(None, window);
    }

    fn popup_surface_image(&self) -> Option<Arc<RenderImage>> {
        self.popup_gpu_token
            .as_ref()
            .map(GpuSurfaceToken::image)
            .or_else(|| self.popup_image.clone())
    }

    fn fail(&mut self, error: String, window: &mut Window) {
        eprintln!(
            "omasium: tab 1 document {} · {error}",
            self.surface.document
        );
        self.surface.fail(error);
        self.busy = false;
        self.cursor = CursorKind::Default;
        self.pointer.reset_document();
        self.kinetic.reset();
        self.scroll_inertia_task = None;
        self.pinch_scale = 1.0;
        self.clear_popup(window);
        self.release_pending_future_frame();
        self.set_image(None, window);
        self.set_gpu_token(None, window);
        self.set_retained_gpu_token(None, window);
        self.a11y.clear();
    }

    fn presented_frame(&self) -> Option<PresentedFrame> {
        if !self.surface.can_display_retained() {
            return None;
        }
        let image = match self.mode {
            RenderMode::Software => self.image.clone()?,
            RenderMode::Accelerated => {
                if self.accelerated_unavailable.is_some() {
                    return None;
                }
                self.gpu_token
                    .as_ref()
                    .or(self.retained_gpu_token.as_ref())
                    .map(GpuSurfaceToken::image)?
            }
        };
        Some(PresentedFrame {
            image,
            meta: self.surface.presented?,
        })
    }
}

impl Shell {
    pub(super) fn committed_address(&self) -> &str {
        if self.live.as_ref().is_some_and(|l| l.surface.document == 0) {
            ""
        } else {
            self.page.address()
        }
    }

    pub(super) fn sync_display_frame_rate(&mut self, window: &Window, cx: &gpui::App) {
        let fps = frame_rate_from_interval(window.refresh_interval(cx));
        if let Some(live) = &mut self.live
            && live.target_fps != fps
        {
            live.target_fps = fps;
            self.send(Control::SetFrameRate(fps));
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

    pub(super) fn set_view_visible(&mut self, visible: bool) {
        if !visible {
            self.cancel_scroll_inertia();
        }
        if let Some(live) = &mut self.live
            && let Some(consumer) = &mut live.gpu_consumer
        {
            consumer.set_visible(visible);
            live.flush_frame_control();
        }
    }

    fn dispatch_a11y_action(
        &mut self,
        key: A11yNodeKey,
        action: A11yAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chrome.overlay.is_some() {
            return;
        }
        let Some(live) = &mut self.live else { return };
        if live.surface.error.is_some() {
            return;
        }
        let needs_focus = matches!(
            action,
            A11yAction::Focus | A11yAction::Activate | A11yAction::SetValue(_)
        );
        match live.a11y.build_action_request(key, action) {
            Ok(command) => {
                if needs_focus {
                    self.focus_page(window, cx);
                }
                self.send(command);
            }
            Err(status) => {
                eprintln!("omasium: rejected local a11y action -> {status:?}");
            }
        }
    }

    pub(super) fn close_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.chrome.overlay = None;
        self.page_input.update(cx, |p, _| p.detach_sink());
        if let Some(mut live) = self.live.take() {
            live.a11y.clear();
            live.clear_popup(window);
            live.clear_surface(window);
        }
    }

    pub(super) fn start_browser(
        &mut self,
        route: Route,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mode = self.effective_render_mode();
        self.start_browser_in_mode(route, mode, window, cx);
    }

    fn start_browser_in_mode(
        &mut self,
        route: Route,
        mode: RenderMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_browser(window, cx);
        let target_fps = frame_rate_from_interval(window.refresh_interval(cx));
        let layout = PageLayout::new(
            1,
            initial_bounds(window, self.chrome),
            window.scale_factor(),
        );
        let session_id = SessionId(NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed));
        let geometry_rev = GeometryRevision(layout.revision);
        let mut gpu_consumer = None;
        let mut popup_gpu_consumer = None;
        let mut capabilities = None;
        let mut accelerated_unavailable = None;
        let mut release_rx = None;

        if mode == RenderMode::Accelerated {
            if let Some(registry) = gpui_renderer_wgpu::active_surface_registry() {
                let mut consumer = OwnedFrameConsumer::new(
                    Arc::clone(&registry),
                    session_id,
                    SurfaceKind::MainPage,
                    geometry_rev,
                );
                let mut popup_consumer = OwnedFrameConsumer::new(
                    registry,
                    session_id,
                    SurfaceKind::Popup,
                    GeometryRevision(0),
                );
                let (wake_tx, wake_rx) = async_channel::bounded::<()>(1);
                let waker: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                    let _ = wake_tx.try_send(());
                });
                consumer.set_release_waker(Arc::clone(&waker));
                popup_consumer.set_release_waker(waker);
                release_rx = Some(wake_rx);
                let caps = consumer.capabilities();
                if let AcceleratedStatus::Unavailable {
                    reason,
                    missing_guarantees,
                } = consumer.status()
                {
                    eprintln!("omasium: accelerated surface unavailable · {reason}");
                    accelerated_unavailable = Some((reason, missing_guarantees));
                }
                capabilities = Some(caps);
                gpu_consumer = Some(consumer);
                popup_gpu_consumer = Some(popup_consumer);
            } else {
                let reason = "GPUI wgpu renderer registry is not initialized".to_string();
                eprintln!("omasium: accelerated surface unavailable · {reason}");
                accelerated_unavailable = Some((
                    reason,
                    vec!["No active gpui_renderer_wgpu ExternalSurfaceRegistry".into()],
                ));
            }
        }
        let mut live = Live {
            session: None,
            listener: None,
            frame_listener: None,
            release_listener: None,
            mode,
            target_fps,
            surface: SurfaceState::new(layout),
            image: None,
            gpu_consumer,
            gpu_token: None,
            retained_gpu_token: None,
            popup_gpu_consumer,
            popup_gpu_token: None,
            pending_future_frame: None,
            accelerated_unavailable,
            logged_revision: 0,
            logged_fallback_revision: 0,
            popup: PopupTracker::default(),
            popup_image: None,
            cursor: CursorKind::Default,
            pointer: PointerRouter::default(),
            kinetic: KineticScroller::default(),
            scroll_inertia_task: None,
            pinch_scale: 1.0,
            title: String::new(),
            busy: true,
            back: false,
            forward: false,
            started: Instant::now(),
            a11y: PageA11yBridge::new(),
        };
        match engine::Session::start(route, layout, mode, session_id, target_fps, capabilities) {
            Ok((session, channels)) => {
                let sender = session.sender();
                self.page_input.update(cx, |p, _| {
                    p.attach_sink(Rc::new(move |cmd| sender.send(&cmd)));
                });
                if let Some(cmd) = live.a11y.sync_active(window.is_a11y_active()) {
                    session.send(&cmd);
                }
                live.session = Some(session);
                let rx = channels.control;
                live.listener = Some(cx.spawn_in(window, async move |this, cx| {
                    while let Some(batch) = rx.recv_batch().await {
                        if this
                            .update_in(cx, |shell, window, cx| {
                                shell.update_page_batch(batch, window, cx)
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
                            live.a11y.reset_sync_for_new_session();
                            live.fail("Browser engine disconnected".into(), window);
                        }
                        if !shell.editing(window, cx) && shell.chrome.overlay.is_none() {
                            shell.focus.focus(window, cx);
                        }
                        cx.notify();
                    });
                }));
                if let Some(frame_rx) = channels.frames {
                    live.frame_listener = Some(cx.spawn_in(window, async move |this, cx| {
                        while let Ok(first) = frame_rx.recv().await {
                            let mut batch = vec![first];
                            while let Ok(next) = frame_rx.try_recv() {
                                batch.push(next);
                            }
                            if this
                                .update_in(cx, |shell, window, cx| {
                                    shell.update_gpu_frames(batch, window, cx)
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                    }));
                }
                if let Some(wake_rx) = release_rx {
                    live.release_listener = Some(cx.spawn_in(window, async move |this, cx| {
                        while wake_rx.recv().await.is_ok() {
                            if this
                                .update_in(cx, |shell, window, cx| {
                                    shell.flush_gpu_releases(window, cx)
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                    }));
                }
            }
            Err(error) => live.fail(error.to_string(), window),
        }
        self.live = Some(live);
    }

    fn measure_page(
        &mut self,
        measured: PageBounds,
        scale: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaintSnapshot> {
        let next = self.live.as_mut()?.surface.measure(measured, scale);
        if let Some(layout) = next {
            self.suspend_page_interaction(window, cx);
            if let Some(live) = &mut self.live
                && live.mode == RenderMode::Accelerated
            {
                live.release_pending_future_frame();
                if live.surface.can_display_retained() {
                    if let Some(current) = live.gpu_token.take() {
                        live.set_retained_gpu_token(Some(current), window);
                    }
                } else {
                    live.clear_surface(window);
                }
                self.page_input.update(cx, |p, _| p.set_ready(false));
                let retained_id = live
                    .retained_gpu_token
                    .as_ref()
                    .map(GpuSurfaceToken::image_id);
                if let Some(consumer) = &mut live.gpu_consumer {
                    if let Some(old) = consumer.set_geometry(GeometryRevision(layout.revision))
                        && Some(old.image_id()) != retained_id
                    {
                        let _ = window.drop_image(old.image());
                    }
                    live.flush_frame_control();
                }
            }
            self.send(Control::Resize(layout));
        }
        let live = self.live.as_ref()?;
        let frame = live.presented_frame()?;
        Some(PaintSnapshot {
            slot: live.surface.layout.snapped,
            frame,
        })
    }

    fn flush_gpu_releases(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(live) = &mut self.live else { return };
        let mut device_lost = false;
        if let Some(consumer) = &mut live.gpu_consumer
            && let Some(old) = consumer.sync_device_generation()
        {
            let _ = window.drop_image(old.image());
            device_lost = true;
        }
        if let Some(popup_consumer) = &mut live.popup_gpu_consumer
            && let Some(old) = popup_consumer.sync_device_generation()
        {
            let _ = window.drop_image(old.image());
            live.set_popup_gpu_token(None, window);
        }
        if device_lost {
            live.gpu_token = None;
            live.set_retained_gpu_token(None, window);
            live.surface.presented = None;
            self.page_input.update(cx, |p, _| p.set_ready(false));
        }
        live.flush_frame_control();
    }

    fn update_gpu_frames(
        &mut self,
        messages: Vec<ProducerMessage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut main_batch = Vec::new();
        let mut popup_batch = Vec::new();
        for message in messages {
            let is_popup = match &message {
                ProducerMessage::PoolAllocate(alloc) => alloc.surface == SurfaceKind::Popup,
                ProducerMessage::FrameReady(frame) => frame.surface == SurfaceKind::Popup,
                ProducerMessage::ProducerCongested { surface, .. } => {
                    *surface == SurfaceKind::Popup
                }
                ProducerMessage::PoolDestroy { pool, .. } => pool.0 > POPUP_POOL_GEN_OFFSET,
                ProducerMessage::AcceleratedUnavailable { .. } => false,
            };
            if is_popup {
                popup_batch.push(message);
                continue;
            }
            // If FrameReady on the private frame socket arrives slightly ahead of
            // Update::Committed on the control socket, hold at most one future
            // frame without presenting it until the document commits.
            if let ProducerMessage::FrameReady(frame) = message {
                let Some(live) = &mut self.live else { return };
                if frame.document.0 > live.surface.document {
                    live.release_pending_future_frame();
                    live.pending_future_frame = Some(frame);
                    continue;
                }
                main_batch.push(ProducerMessage::FrameReady(frame));
            } else {
                main_batch.push(message);
            }
        }
        let mut changed = false;
        if !main_batch.is_empty() {
            changed |= self.apply_main_gpu_messages(main_batch, window, cx);
        }
        if !popup_batch.is_empty() {
            changed |= self.apply_popup_gpu_messages(popup_batch, window);
        }
        if let Some(live) = &mut self.live {
            live.flush_frame_control();
        }
        if changed {
            cx.notify();
        }
    }

    fn apply_main_gpu_messages(
        &mut self,
        messages: Vec<ProducerMessage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(live) = &mut self.live else {
            return false;
        };
        let Some(consumer) = &mut live.gpu_consumer else {
            return false;
        };
        if let Some(old) = consumer.sync_device_generation() {
            let _ = window.drop_image(old.image());
            live.gpu_token = None;
            if let Some(retained) = live.retained_gpu_token.take() {
                let _ = window.drop_image(retained.image());
            }
            live.surface.presented = None;
            self.page_input.update(cx, |p, _| p.set_ready(false));
        }
        let mut became_ready = false;
        let mut became_unavailable = false;
        let mut failure = None;
        for message in messages {
            if matches!(message, ProducerMessage::ProducerCongested { .. })
                && !live.surface.is_geometry_synced()
                && let Some(retained) = live.retained_gpu_token.take()
            {
                // Release the final old-geometry DMA-BUF slot immediately if
                // the producer hit congestion or transient OOM mid-resize.
                let _ = window.drop_image(retained.image());
            }
            if let Err(reason) = consumer.handle_producer_message(message) {
                let missing = match consumer.status() {
                    AcceleratedStatus::Unavailable {
                        missing_guarantees, ..
                    }
                    | AcceleratedStatus::Active {
                        missing_guarantees, ..
                    } => missing_guarantees,
                };
                failure = Some((reason, missing));
                break;
            }
        }
        let mut changed = false;
        if let Some((reason, missing)) = failure {
            eprintln!("omasium: accelerated surface unavailable · {reason}");
            live.accelerated_unavailable = Some((reason, missing));
            live.clear_surface(window);
            became_unavailable = true;
            changed = true;
        } else if let Some((token, previous)) = consumer.acquire_next_token() {
            let doc = live.surface.document;
            let rev = live.surface.layout.revision;
            if live.logged_revision != rev {
                live.logged_revision = rev;
                eprintln!(
                    "omasium: tab 1 document {} · first frame {}×{} at {} ms (rev {rev}, scale {}×, GPU, cpu_upload_bytes={})",
                    doc,
                    token.width(),
                    token.height(),
                    live.started.elapsed().as_millis(),
                    live.surface.layout.scale,
                    consumer.gpu_counters().cpu_upload_bytes,
                );
            }
            live.surface
                .accept_gpu_frame(doc, rev, token.width(), token.height());
            live.gpu_token = Some(token);
            live.set_retained_gpu_token(None, window);
            became_ready = true;
            changed = true;
            if let Some(old) = previous {
                let _ = window.drop_image(old.image());
            }
        }
        if became_ready {
            self.page_input.update(cx, |p, _| p.set_ready(true));
        } else if became_unavailable {
            self.page_input.update(cx, |p, _| p.set_ready(false));
        }
        changed
    }

    fn apply_popup_gpu_messages(
        &mut self,
        messages: Vec<ProducerMessage>,
        window: &mut Window,
    ) -> bool {
        let Some(live) = &mut self.live else {
            return false;
        };
        let Some(consumer) = &mut live.popup_gpu_consumer else {
            return false;
        };
        if let Some(old) = consumer.sync_device_generation() {
            let _ = window.drop_image(old.image());
            if let Some(popup_old) = live.popup_gpu_token.take() {
                let _ = window.drop_image(popup_old.image());
            }
        }
        for message in messages {
            if let ProducerMessage::PoolAllocate(ref alloc) = message
                && let Some(old) = consumer.set_geometry(alloc.geometry)
            {
                let _ = window.drop_image(old.image());
            }
            let _ = consumer.handle_producer_message(message);
        }
        if let Some((token, previous)) = consumer.acquire_next_token() {
            live.popup_gpu_token = Some(token);
            if let Some(old) = previous {
                let _ = window.drop_image(old.image());
            }
            return true;
        }
        false
    }

    fn update_page_batch(
        &mut self,
        batch: Vec<engine::Message>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut notify = false;
        for message in batch {
            notify |= self.update_page(message, window, cx);
        }
        if notify {
            cx.notify();
        }
    }

    fn update_page(
        &mut self,
        message: engine::Message,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(live) = &mut self.live else {
            return false;
        };
        let event = message.event;
        if event.document < live.surface.document {
            return false;
        }
        match event.kind {
            Update::Committed(route) => {
                live.surface.commit(event.document);
                live.logged_revision = 0;
                live.logged_fallback_revision = 0;
                self.page = Page::Web(route.clone());
                live.title.clear();
                live.cursor = CursorKind::Default;
                live.pointer.reset_document();
                live.kinetic.reset();
                live.scroll_inertia_task = None;
                live.pinch_scale = 1.0;
                live.clear_popup(window);
                live.set_image(None, window);
                live.set_gpu_token(None, window);
                live.set_retained_gpu_token(None, window);
                if let Some(consumer) = &mut live.gpu_consumer
                    && let Some(old) = consumer.set_document(DocumentId(event.document))
                {
                    let _ = window.drop_image(old.image());
                }
                if let Some(popup_consumer) = &mut live.popup_gpu_consumer
                    && let Some(old) = popup_consumer.set_document(DocumentId(event.document))
                {
                    let _ = window.drop_image(old.image());
                }
                live.flush_frame_control();
                let deferred_frame = match live.pending_future_frame.as_ref() {
                    Some(frame) if frame.document.0 == event.document => {
                        live.pending_future_frame.take()
                    }
                    Some(frame) if frame.document.0 < event.document => {
                        live.release_pending_future_frame();
                        None
                    }
                    _ => None,
                };
                live.a11y.on_committed(event.document);
                eprintln!(
                    "omasium: tab 1 document {} · committed {}",
                    event.document,
                    route.url()
                );
                window.set_window_title("omasium");
                self.page_input.update(cx, |p, cx| {
                    p.on_document_committed(event.document, window, cx)
                });
                if self.chrome.overlay.is_none() && !self.editing(window, cx) {
                    self.restore_address(window, cx);
                    self.focus_page(window, cx);
                }
                if let Some(frame) = deferred_frame {
                    self.update_gpu_frames(vec![ProducerMessage::FrameReady(frame)], window, cx);
                }
            }
            Update::Address(route) => {
                if event.document != live.surface.document || live.surface.error.is_some() {
                    return false;
                }
                self.page = Page::Web(route);
                if !self.editing(window, cx) {
                    self.restore_address(window, cx);
                }
            }
            Update::Failed(reason) => {
                live.fail(reason, window);
                self.page_input
                    .update(cx, |p, cx| p.on_document_invalidated(window, cx));
                if !self.editing(window, cx) && self.chrome.overlay.is_none() {
                    self.focus.focus(window, cx);
                }
            }
            Update::RendererExited(code) => {
                live.fail(format!("Page renderer exited ({code})"), window);
                self.page_input
                    .update(cx, |p, cx| p.on_document_invalidated(window, cx));
                if !self.editing(window, cx) && self.chrome.overlay.is_none() {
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
                    return false;
                }
                window.set_window_title(&format!("{title} — omasium"));
                live.title = title;
            }
            Update::Cursor(cursor) => {
                if event.document != live.surface.document || live.surface.error.is_some() {
                    return false;
                }
                live.cursor = cursor;
            }
            Update::Fullscreen(fullscreen) => {
                if event.document != live.surface.document || live.surface.error.is_some() {
                    return false;
                }
                if self.chrome.fullscreen != fullscreen {
                    self.chrome.fullscreen = fullscreen;
                    live.clear_popup(window);
                    if window.is_fullscreen() != fullscreen {
                        window.toggle_fullscreen();
                    }
                }
            }
            Update::PopupShow { popup_id, visible } => {
                if event.document != live.surface.document || live.surface.error.is_some() {
                    return false;
                }
                if visible
                    && (self.chrome.overlay.is_some()
                        || !live.surface.is_geometry_synced()
                        || !self.page_input.read(cx).focus_handle().is_focused(window))
                {
                    live.popup.on_show(popup_id, false);
                    live.set_popup_image(None, window);
                    live.set_popup_gpu_token(None, window);
                    self.send(Control::DismissPopup);
                    return false;
                }
                if live.popup.on_show(popup_id, visible) {
                    live.set_popup_image(None, window);
                    if !visible {
                        live.set_popup_gpu_token(None, window);
                    }
                    if let Some(popup_consumer) = &mut live.popup_gpu_consumer {
                        if visible
                            && let Some(old) =
                                popup_consumer.set_geometry(GeometryRevision(popup_id))
                        {
                            let _ = window.drop_image(old.image());
                        }
                        live.flush_frame_control();
                    }
                    self.page_input.update(cx, |p, cx| {
                        p.set_popup_open(visible, cx);
                        if visible {
                            p.focus_popup(true, window, cx);
                        }
                    });
                }
            }
            Update::PopupRect { popup_id, rect } => {
                if event.document != live.surface.document || live.surface.error.is_some() {
                    return false;
                }
                let previous = live.popup.cef_rect();
                if !live.popup.on_rect(popup_id, rect) {
                    return false;
                }
                if previous.is_some() && previous != Some(rect) {
                    live.set_popup_image(None, window);
                    live.set_popup_gpu_token(None, window);
                }
            }
            Update::PopupPaint {
                popup_id,
                rect,
                width,
                height,
            } => {
                if event.document != live.surface.document || live.surface.error.is_some() {
                    return false;
                }
                if !live.popup.accepts_paint(popup_id, rect) {
                    return false;
                }
                let Some(image) = image::RgbaImage::from_raw(width, height, message.pixels) else {
                    return false;
                };
                live.set_popup_image(
                    Some(Arc::new(RenderImage::new([image::Frame::new(image)]))),
                    window,
                );
            }
            Update::Paint {
                layout_revision,
                scale,
                scale_mode,
                width,
                height,
                ..
            } => {
                // Never mask incomplete GPU acceleration with software CPU pixels.
                if live.mode != RenderMode::Software {
                    return false;
                }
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
                    return false;
                }
                // GPUI's RenderImage stores BGRA, matching CEF's software output.
                let Some(image) = image::RgbaImage::from_raw(width, height, message.pixels) else {
                    return false;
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
            Update::A11yTree(delta) => {
                if !live.a11y.on_tree_delta(event.document, delta) {
                    return false;
                }
            }
            Update::A11yLocations(changes) => {
                if !live.a11y.on_locations(event.document, &changes) {
                    return false;
                }
            }
            Update::A11yActionResult(outcome) => {
                live.a11y.on_action_outcome(outcome);
            }
        }
        true
    }

    pub(super) fn send(&self, command: Control) {
        if let Some(session) = self.live.as_ref().and_then(|l| l.session.as_ref()) {
            session.send(&command);
        }
    }

    pub(super) fn cancel_page_capture(&mut self) {
        let cancel = self
            .live
            .as_mut()
            .and_then(|live| live.pointer.cancel_capture());
        if let Some(out) = cancel {
            self.dispatch_pointer_out(out);
        }
    }

    pub(super) fn suspend_page_interaction(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_scroll_inertia();
        let events = self
            .live
            .as_mut()
            .map(|live| {
                live.clear_popup(window);
                live.pointer.on_overlay_opened()
            })
            .unwrap_or_default();
        for out in events {
            self.dispatch_pointer_out(out);
        }
        self.page_input
            .update(cx, |p, cx| p.set_popup_open(false, cx));
        self.send(Control::DismissPopup);
    }

    pub(super) fn open_overlay(
        &mut self,
        kind: OverlayKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chrome.overlay == Some(kind) {
            self.dismiss_overlay(None, window, cx);
            return;
        }
        self.chrome.open(kind);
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

    pub(super) fn dismiss_overlay(
        &mut self,
        button: Option<PointerButton>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chrome.overlay.take().is_none() {
            return;
        }
        if let (Some(btn), Some(live)) = (button, self.live.as_mut()) {
            live.pointer.suppress_until_release(btn);
        }
        if !self
            .page_input
            .update(cx, |p, cx| p.resume_from_overlay(window, cx))
        {
            self.focus.focus(window, cx);
        }
        cx.notify();
    }

    pub(super) fn toggle_rail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.chrome.rail_open = !self.chrome.rail_open;
        self.suspend_page_interaction(window, cx);
        cx.notify();
    }

    pub(super) fn toggle_inspector(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.chrome.inspector_open = !self.chrome.inspector_open;
        self.suspend_page_interaction(window, cx);
        cx.notify();
    }

    pub(super) fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.chrome.fullscreen = !self.chrome.fullscreen;
        self.suspend_page_interaction(window, cx);
        if window.is_fullscreen() != self.chrome.fullscreen {
            window.toggle_fullscreen();
        }
        cx.notify();
    }

    fn navigate(&mut self, command: Control, window: &mut Window, cx: &mut Context<Self>) {
        self.chrome.overlay = None;
        self.suspend_page_interaction(window, cx);
        if matches!(command, Control::Reload)
            && self.live.as_ref().is_some_and(|l| !l.connected())
            && let Page::Web(route) = self.page.clone()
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

    fn dispatch_pointer_out(&self, out: PointerEventOut) {
        match out {
            PointerEventOut::Input {
                x,
                y,
                modifiers,
                action,
            } => {
                if let Some(live) = &self.live
                    && live.surface.is_geometry_synced()
                {
                    self.send(Control::Input {
                        document: live.surface.document,
                        layout_revision: live.surface.layout.revision,
                        input: Input::Pointer {
                            x,
                            y,
                            modifiers,
                            action,
                        },
                    });
                }
            }
            PointerEventOut::CancelCapture => self.send(Control::CancelCapture),
        }
    }

    fn tab(&mut self, reverse: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(kind) = self.chrome.overlay {
            if kind == OverlayKind::Palette {
                self.chrome.step(reverse);
                cx.notify();
            }
            return;
        }
        if self.editing(window, cx) {
            self.focus_page(window, cx);
        } else {
            self.page_input
                .update(cx, |p, _| p.handle_tab(reverse, window));
        }
    }

    fn routing_context(&self) -> Option<RoutingContext> {
        let live = self.live.as_ref()?;
        if !live.surface.is_geometry_synced() {
            return None;
        }
        let geometry = live.geometry();
        let popup = live.popup.placement(&geometry);
        Some(RoutingContext {
            overlay_open: self.chrome.overlay.is_some(),
            geometry,
            popup,
        })
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_scroll_inertia();
        let Some(routing) = self.routing_context() else {
            return;
        };
        let out = {
            let Some(live) = &mut self.live else { return };
            let (_, out) = live.pointer.on_mouse_down(
                f32::from(event.position.x),
                f32::from(event.position.y),
                pointer_button(event.button),
                event.click_count as i32,
                flags(event.modifiers),
                routing,
            );
            out
        };
        if let Some(out) = out {
            if routing.popup.is_some() {
                self.page_input
                    .update(cx, |p, cx| p.focus_popup(true, window, cx));
            } else {
                self.focus_page(window, cx);
            }
            self.dispatch_pointer_out(out);
            cx.notify();
        }
    }

    fn handle_window_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        hovered: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(routing) = self.routing_context() else {
            return;
        };
        let outputs = {
            let Some(live) = &mut self.live else { return };
            let pressed = event.pressed_button.map(pointer_button);
            if !live.pointer.is_captured() && !hovered {
                if live.pointer.is_hovered() {
                    live.pointer.on_mouse_move(
                        routing.geometry.snapped.x - 1.0,
                        routing.geometry.snapped.y - 1.0,
                        pressed,
                        flags(event.modifiers),
                        routing,
                    )
                } else {
                    Vec::new()
                }
            } else {
                live.pointer.on_mouse_move(
                    f32::from(event.position.x),
                    f32::from(event.position.y),
                    pressed,
                    flags(event.modifiers),
                    routing,
                )
            }
        };
        for out in outputs {
            self.dispatch_pointer_out(out);
        }
        if self.chrome.inspector_open {
            cx.notify();
        }
    }

    fn handle_window_mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) -> bool {
        let Some(routing) = self.routing_context() else {
            return false;
        };
        let (was_captured, out) = {
            let Some(live) = &mut self.live else {
                return false;
            };
            let was_captured = live.pointer.is_captured();
            let out = live.pointer.on_mouse_up(
                f32::from(event.position.x),
                f32::from(event.position.y),
                pointer_button(event.button),
                event.click_count as i32,
                flags(event.modifiers),
                routing,
            );
            (was_captured, out)
        };
        if let Some(out) = out {
            self.dispatch_pointer_out(out);
            cx.notify();
        }
        was_captured
    }

    fn handle_window_mouse_exit(&mut self, event: &MouseExitEvent, cx: &mut Context<Self>) {
        self.cancel_scroll_inertia();
        let outputs = {
            let Some(live) = &mut self.live else { return };
            let geom = live.geometry();
            live.pointer.on_mouse_exit(
                f32::from(event.position.x),
                f32::from(event.position.y),
                flags(event.modifiers),
                &geom,
            )
        };
        if !outputs.is_empty() {
            for out in outputs {
                self.dispatch_pointer_out(out);
            }
            cx.notify();
        }
    }

    fn dispatch_kinetic_events(&mut self, events: Vec<KineticWheelEvent>) {
        if events.is_empty() {
            return;
        }
        let Some(routing) = self.routing_context() else {
            return;
        };
        let outputs: Vec<PointerEventOut> = {
            let Some(live) = &mut self.live else { return };
            events
                .into_iter()
                .filter_map(|ev| {
                    live.pointer
                        .on_wheel(ev.window_x, ev.window_y, ev.wheel, ev.modifiers, routing)
                })
                .collect()
        };
        for out in outputs {
            self.dispatch_pointer_out(out);
        }
    }

    fn cancel_scroll_inertia(&mut self) {
        let events = {
            let Some(live) = &mut self.live else { return };
            live.scroll_inertia_task = None;
            live.kinetic.cancel()
        };
        self.dispatch_kinetic_events(events);
    }

    fn step_scroll_inertia(
        &mut self,
        now: Instant,
        window: &Window,
        cx: &gpui::App,
    ) -> KineticNext {
        let frame_interval = window
            .refresh_interval(cx)
            .unwrap_or(Duration::from_micros(16_667));
        let (events, next) = {
            let Some(live) = &mut self.live else {
                return KineticNext::Idle;
            };
            live.kinetic.tick(now, frame_interval)
        };
        self.dispatch_kinetic_events(events);
        if next == KineticNext::Idle
            && let Some(live) = &mut self.live
        {
            live.scroll_inertia_task = None;
        }
        next
    }

    fn ensure_scroll_inertia_task(
        &mut self,
        initial_wait: Duration,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let already_running = self
            .live
            .as_ref()
            .is_some_and(|live| live.scroll_inertia_task.is_some());
        if already_running {
            return;
        }
        let task = cx.spawn_in(window, async move |this, cx| {
            let mut next_deadline = Instant::now() + initial_wait;
            loop {
                let wait = next_deadline.saturating_duration_since(Instant::now());
                if !wait.is_zero() {
                    cx.background_executor().timer(wait).await;
                }
                let now = Instant::now();
                let next = this
                    .update_in(cx, |shell, window, cx| {
                        shell.step_scroll_inertia(now, window, cx)
                    })
                    .unwrap_or(KineticNext::Idle);
                match next {
                    KineticNext::Idle => break,
                    KineticNext::Wait(delay) => {
                        next_deadline = (next_deadline + delay).max(Instant::now());
                    }
                }
            }
        });
        if let Some(live) = &mut self.live {
            live.scroll_inertia_task = Some(task);
        }
    }

    fn handle_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(routing) = self.routing_context() else {
            return;
        };
        let window_x = f32::from(event.position.x);
        let window_y = f32::from(event.position.y);
        let mods = flags(event.modifiers);
        match event.delta {
            ScrollDelta::Pixels(delta) => {
                let dx = f32::from(delta.x);
                let dy = f32::from(delta.y);
                let (events, next) = {
                    let Some(live) = &mut self.live else { return };
                    live.kinetic.on_pixel_scroll(
                        Instant::now(),
                        window_x,
                        window_y,
                        dx,
                        dy,
                        touch_phase(event.touch_phase),
                        mods,
                    )
                };
                self.dispatch_kinetic_events(events);
                match next {
                    KineticNext::Idle => {
                        if let Some(live) = &mut self.live {
                            live.scroll_inertia_task = None;
                        }
                    }
                    KineticNext::Wait(delay) => {
                        self.ensure_scroll_inertia_task(delay, window, cx);
                    }
                }
            }
            ScrollDelta::Lines(delta) => {
                self.cancel_scroll_inertia();
                let dx = delta.x * 40.0;
                let dy = delta.y * 40.0;
                let wheel = WheelInput {
                    dx,
                    dy,
                    ticks_x: dx / 120.0,
                    ticks_y: dy / 120.0,
                    units: ScrollUnits::Pixel,
                    phase: GesturePhase::None,
                    momentum: GesturePhase::None,
                };
                if wheel.dx == 0.0 && wheel.dy == 0.0 {
                    return;
                }
                let out = self.live.as_mut().and_then(|live| {
                    live.pointer
                        .on_wheel(window_x, window_y, wheel, mods, routing)
                });
                if let Some(out) = out {
                    self.dispatch_pointer_out(out);
                }
            }
        }
    }

    fn handle_pinch(&mut self, event: &PinchEvent) {
        self.cancel_scroll_inertia();
        let Some(routing) = self.routing_context() else {
            return;
        };
        let out = self.live.as_mut().and_then(|live| {
            let kind = match event.phase {
                TouchPhase::Started => {
                    live.pinch_scale = 1.0;
                    GestureKind::PinchBegin
                }
                TouchPhase::Moved => {
                    let prev = live.pinch_scale.max(0.05);
                    let next = (prev + event.delta).max(0.05);
                    live.pinch_scale = next;
                    GestureKind::PinchUpdate {
                        scale: (next / prev).clamp(0.05, 20.0),
                    }
                }
                TouchPhase::Ended | TouchPhase::Cancelled => {
                    live.pinch_scale = 1.0;
                    GestureKind::PinchEnd
                }
            };
            live.pointer.on_gesture(
                f32::from(event.position.x),
                f32::from(event.position.y),
                kind,
                flags(event.modifiers),
                routing,
            )
        });
        if let Some(out) = out {
            self.dispatch_pointer_out(out);
        }
    }

    fn page_surface(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let page_input = self.page_input.clone();
        let page_focus = page_input.read(cx).focus_handle();
        let live = self.live.as_ref().unwrap();
        let popup_image = live.popup_surface_image();
        let popup_tracker = live.popup;
        let cursor = gpui_cursor(live.cursor);
        let geometry_cell = live.a11y.geometry_cell();
        let bindings_cell = live.a11y.bindings_cell();
        let has_a11y_nodes = live.a11y.document_state().node_count() > 0;
        let a11y_label = if live.title.is_empty() {
            "Web page".to_owned()
        } else {
            live.title.clone()
        };
        let shell = cx.entity().downgrade();
        let a11y_shell = shell.clone();
        let move_shell = shell.clone();
        let up_shell = shell.clone();
        let exit_shell = shell.clone();

        div()
            .id("web-view")
            .role(Role::WebView)
            .aria_label(a11y_label)
            .track_focus(&page_focus)
            .key_context(PAGE_KEY_CONTEXT)
            .when(has_a11y_nodes, |el| {
                el.a11y_synthetic_children(live.a11y.subtree_builder(self.chrome.overlay.is_some()))
            })
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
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
                this.cancel_scroll_inertia();
                this.page_input
                    .update(cx, |p, cx| p.handle_key_down(e, window, cx));
            }))
            .on_key_up(cx.listener(|this, e: &KeyUpEvent, window, cx| {
                this.page_input
                    .update(cx, |p, _| p.handle_key_up(e, window));
            }))
            .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                this.handle_mouse_down(event, window, cx);
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                this.handle_scroll(event, window, cx);
            }))
            .on_pinch(cx.listener(|this, event: &PinchEvent, _, _| {
                this.handle_pinch(event);
            }))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let measured = page_bounds_from_gpui(bounds);
                        let scale = window.scale_factor();
                        PageA11yBridge::record_measured_bounds(&geometry_cell, bounds, scale);
                        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                        let snapshot = shell
                            .update(cx, |shell, cx| {
                                let frame = shell.measure_page(measured, scale, window, cx)?;
                                let live = shell.live.as_ref()?;
                                Some((frame, live.geometry(), live.surface.is_geometry_synced()))
                            })
                            .ok()
                            .flatten();
                        (hitbox, snapshot)
                    },
                    move |bounds, (hitbox, snapshot), window, cx| {
                        if window.is_a11y_active() {
                            let entity = a11y_shell.clone();
                            PageA11yBridge::register_frame_actions(
                                &bindings_cell,
                                window,
                                move |key, action, window, cx| {
                                    let _ = entity.update(cx, |shell, cx| {
                                        shell.dispatch_a11y_action(key, action, window, cx);
                                    });
                                },
                            );
                        }
                        let Some((snapshot, geom_snapshot, synced)) = snapshot else {
                            return;
                        };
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

                        window.with_content_mask(Some(ContentMask { bounds }), |window| {
                            let _ = window.paint_image(
                                slot,
                                image_bounds,
                                Default::default(),
                                snapshot.frame.image,
                                0,
                                false,
                            );
                            if synced
                                && let (Some(popup_image), Some(placed)) =
                                    (popup_image, popup_tracker.placement(&geom_snapshot))
                            {
                                let drawn =
                                    gpui_bounds(placed.window_drawn_bounds(geom_snapshot.snapped));
                                let clipped =
                                    gpui_bounds(placed.window_clip_bounds(geom_snapshot.snapped))
                                        .intersect(&bounds);
                                let _ = window.paint_image(
                                    clipped,
                                    drawn,
                                    Default::default(),
                                    popup_image,
                                    0,
                                    false,
                                );
                            }
                        });

                        window.set_cursor_style(cursor, &hitbox);

                        // Window-level listeners keep captured drags alive across
                        // the rail, origin bar and inspector, and always release or
                        // cancel cleanly when leaving the page.
                        let move_hitbox = hitbox.clone();
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                            if phase != DispatchPhase::Bubble {
                                return;
                            }
                            let hovered = move_hitbox.is_hovered(window);
                            let _ = move_shell.update(cx, |this, cx| {
                                this.handle_window_mouse_move(event, hovered, cx);
                            });
                        });
                        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                            if phase != DispatchPhase::Capture {
                                return;
                            }
                            let consumed = up_shell
                                .update(cx, |this, cx| this.handle_window_mouse_up(event, cx))
                                .unwrap_or(false);
                            if consumed {
                                cx.stop_propagation();
                            }
                        });
                        window.on_mouse_event(move |event: &MouseExitEvent, phase, _, cx| {
                            if phase != DispatchPhase::Bubble {
                                return;
                            }
                            let _ = exit_shell.update(cx, |this, cx| {
                                this.handle_window_mouse_exit(event, cx);
                            });
                        });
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
        let a11y_sync = if let Some(live) = &mut self.live {
            if let Some(consumer) = &mut live.gpu_consumer {
                if let Some(old) = consumer.sync_device_generation() {
                    let _ = window.drop_image(old.image());
                    live.gpu_token = None;
                    live.set_retained_gpu_token(None, window);
                    live.surface.presented = None;
                    self.page_input.update(cx, |p, _| p.set_ready(false));
                }
                if let Some(popup_consumer) = &mut live.popup_gpu_consumer
                    && let Some(old) = popup_consumer.sync_device_generation()
                {
                    let _ = window.drop_image(old.image());
                    live.set_popup_gpu_token(None, window);
                }
                live.flush_frame_control();
            }
            live.a11y.sync_active(window.is_a11y_active())
        } else {
            None
        };
        if let Some(cmd) = a11y_sync {
            self.send(cmd);
        }
        let live = self.live.as_ref().unwrap();
        let geom = live.geometry();
        let popup_placement = live.popup.placement(&geom);
        let editing = self.editing(window, cx);
        let win_width = f32::from(window.viewport_size().width) as i32;
        let nav_button =
            |label: &'static str, glyph: &'static str, enabled: bool, action: Control| {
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
        let tool_button =
            |id: &'static str,
             label: &'static str,
             glyph: &'static str,
             active: bool,
             on_click: fn(&mut Shell, &mut Window, &mut Context<Shell>)| {
                div()
                    .id(id)
                    .role(Role::Button)
                    .aria_label(label)
                    .size(px(28.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .bg(rgb(if active {
                        theme.selection
                    } else {
                        theme.background
                    }))
                    .text_color(rgb(if active {
                        theme.accent
                    } else {
                        theme.secondary
                    }))
                    .hover(|s| s.bg(rgb(theme.selection)))
                    .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
                    .child(glyph)
            };
        let status = if self.invalid {
            "Unsupported address"
        } else if editing {
            "Esc to cancel"
        } else if live.surface.error.is_some() {
            "Reload · Ctrl R"
        } else if live.accelerated_unavailable.is_some() {
            "GPU surface unavailable"
        } else if live.busy {
            "Loading…"
        } else if self.page == Page::Web(Route::Controls) {
            "Input controls"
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
            .gap(px(2.))
            .border_b_1()
            .border_color(rgb(theme.border))
            .child(nav_button("Back", "←", live.back, Control::Back))
            .child(nav_button("Forward", "→", live.forward, Control::Forward))
            .child(nav_button("Reload", "↻", true, Control::Reload))
            .child({
                let dialog_entity = cx.entity().downgrade();
                div()
                    .id("Page details")
                    .role(Role::Button)
                    .aria_label("Page details")
                    .size(px(28.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(15.))
                    .text_color(rgb(theme.foreground))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme.selection)))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_overlay(OverlayKind::Dialog, window, cx)
                    }))
                    .on_a11y_action(A11yActionKind::Click, move |_, window, cx| {
                        let _ = dialog_entity.update(cx, |this, cx| {
                            this.open_overlay(OverlayKind::Dialog, window, cx)
                        });
                    })
                    .child("ⓘ")
            })
            .child(tool_button(
                "rail-toggle",
                "Toggle rail",
                "◧",
                self.chrome.rail_open,
                |this, window, cx| this.toggle_rail(window, cx),
            ))
            .child(
                div()
                    .ml(px(6.))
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
            .child(tool_button(
                "palette-toggle",
                "Command palette",
                ">_",
                self.chrome.overlay == Some(OverlayKind::Palette),
                |this, window, cx| this.open_overlay(OverlayKind::Palette, window, cx),
            ))
            .child(tool_button(
                "inspector-toggle",
                "Toggle inspector",
                "◨",
                self.chrome.inspector_open,
                |this, window, cx| this.toggle_inspector(window, cx),
            ))
            .when(win_width > 740, |bar| {
                bar.child(
                    div()
                        .ml(px(12.))
                        .mr(px(6.))
                        .max_w(px(win_width as f32 * 0.3))
                        .truncate()
                        .text_color(rgb(theme.secondary))
                        .child(status.to_string()),
                )
            });

        let workspace = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_row()
            .when(!self.chrome.fullscreen && self.chrome.rail_open, |row| {
                row.child(overlay::render_rail(&self.page, theme, cx))
            })
            .map(|row| {
                if let Some(error) = &live.surface.error {
                    row.child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap(px(12.))
                            .p(px(20.))
                            .child(error.clone())
                            .child({
                                let retry_entity = cx.entity().downgrade();
                                div()
                                    .id("retry")
                                    .role(Role::Button)
                                    .aria_label("Reload page")
                                    .cursor_pointer()
                                    .text_color(rgb(theme.accent))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.navigate(Control::Reload, window, cx)
                                    }))
                                    .on_a11y_action(A11yActionKind::Click, move |_, window, cx| {
                                        let _ = retry_entity.update(cx, |this, cx| {
                                            this.navigate(Control::Reload, window, cx)
                                        });
                                    })
                                    .child("Reload page · Ctrl R")
                            }),
                    )
                } else if let Some((reason, missing)) = &live.accelerated_unavailable {
                    row.child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap(px(10.))
                            .p(px(24.))
                            .child(
                                div()
                                    .text_size(px(theme.size + 2.))
                                    .child("Accelerated GPU surface unavailable"),
                            )
                            .child(
                                div()
                                    .max_w(px(620.))
                                    .text_color(rgb(theme.secondary))
                                    .child(reason.clone()),
                            )
                            .children(missing.iter().take(4).map(|item| {
                                div()
                                    .max_w(px(620.))
                                    .text_size(px((theme.size - 1.).max(12.)))
                                    .text_color(rgb(theme.secondary))
                                    .child(format!("• {item}"))
                            }))
                            .child(
                                div()
                                    .mt(px(6.))
                                    .max_w(px(620.))
                                    .text_color(rgb(theme.sun))
                                    .child("Reloading in software mode recreates the view and discards unsaved form data."),
                            )
                            .child(
                                div()
                                    .id("reload-software")
                                    .role(Role::Button)
                                    .mt(px(4.))
                                    .px(px(12.))
                                    .py(px(6.))
                                    .bg(rgb(theme.field))
                                    .border_1()
                                    .border_color(rgb(theme.accent))
                                    .cursor_pointer()
                                    .text_color(rgb(theme.accent))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if let Page::Web(route) = this.page.clone() {
                                            this.render_preference =
                                                super::RenderPreference::Software;
                                            this.start_browser_in_mode(
                                                route,
                                                RenderMode::Software,
                                                window,
                                                cx,
                                            );
                                            cx.notify();
                                        }
                                    }))
                                    .child("Reload in software mode"),
                            ),
                    )
                } else {
                    row.child(self.page_surface(cx))
                }
            })
            .when(
                !self.chrome.fullscreen && self.chrome.inspector_open,
                |row| {
                    let frame_info = format!(
                        "{} · {} Hz",
                        match live.mode {
                            RenderMode::Accelerated => "GPU DMA-BUF",
                            RenderMode::Software => "Software",
                        },
                        live.target_fps
                    );
                    row.child(overlay::render_inspector(
                        geom,
                        popup_placement,
                        live.cursor,
                        live.pointer.is_captured(),
                        live.surface.document,
                        frame_info,
                        theme,
                        cx,
                    ))
                },
            );

        let a11y_nodes = live.a11y.document_state().node_count();
        let doc_id = live.surface.document;

        div()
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
                        this.chrome.step(key.key == "up");
                        cx.notify();
                    }
                    "enter" => {
                        this.dismiss_overlay(None, window, cx);
                        if kind == OverlayKind::Palette {
                            this.show(Page::Web(this.chrome.selection()), window, cx);
                        }
                    }
                    _ => return,
                }
                cx.stop_propagation();
            }))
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
            .on_action(cx.listener(|this, _: &ToggleRail, window, cx| this.toggle_rail(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleInspector, window, cx| {
                this.toggle_inspector(window, cx)
            }))
            .on_action(cx.listener(|this, _: &TogglePalette, window, cx| {
                this.open_overlay(OverlayKind::Palette, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleDialog, window, cx| {
                this.open_overlay(OverlayKind::Dialog, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleFullscreen, window, cx| {
                this.toggle_fullscreen(window, cx)
            }))
            .on_action(|_: &Close, window, _| window.remove_window())
            .when(!self.chrome.fullscreen, |root| root.child(bar))
            .when(
                self.invalid && !self.chrome.fullscreen && win_width <= 740,
                |root| {
                    root.child(
                        div()
                            .absolute()
                            .top(px(BAR))
                            .right_0()
                            .p(px(8.))
                            .bg(rgb(theme.background))
                            .child("Unsupported address"),
                    )
                },
            )
            .child(workspace)
            // Layer 1: topmost browser dialog or palette overlay.
            .when_some(self.chrome.overlay, |root, kind| {
                root.child(overlay::render_overlay(
                    kind,
                    self.chrome.selection(),
                    self.committed_address(),
                    doc_id,
                    a11y_nodes,
                    &self.dialog_close_focus,
                    theme,
                    cx,
                ))
            })
    }
}

// Chromium event flags. The window executable has no libcef dependency.
fn flags(modifiers: Modifiers) -> u32 {
    (if modifiers.shift { FLAG_SHIFT } else { 0 })
        | (if modifiers.control { FLAG_CONTROL } else { 0 })
        | (if modifiers.alt { FLAG_ALT } else { 0 })
        | (if modifiers.platform { FLAG_COMMAND } else { 0 })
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

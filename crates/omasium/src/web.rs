//! Multi-tab browser-owned navigation, measured page geometry, selectable
//! software or accelerated single-plane GPU surface presentation, Phase 3 E4
//! immediate GPU pool retirement on tab hide, layered CEF popup composition,
//! cursor updates, and top-down pointer routing. View code never touches Vulkan
//! handles or raw descriptors.
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use gpui::accesskit::Action as A11yActionKind;
use gpui::{
    AnyElement, Bounds, ContentMask, Context, CursorStyle, DispatchPhase, Entity, HitboxBehavior,
    KeyDownEvent, KeyUpEvent, Modifiers, MouseDownEvent, MouseExitEvent, MouseMoveEvent,
    MouseUpEvent, PinchEvent, Pixels, RenderImage, Role, ScrollDelta, ScrollEvent, Task,
    TouchPhase, WeakEntity, Window, canvas, div, point, prelude::*, px, rgb, size,
};
use omasium::accessibility::{A11yAction, A11yDocumentState, A11yNodeKey};
use omasium::frame_protocol::{
    ConsumerCapabilities, ConsumerMessage, DocumentId, FramePublication, GeometryRevision,
    POPUP_POOL_GEN_OFFSET, PoolRebuildReason, ProducerMessage, SessionId, SurfaceKind,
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
    Control, Input, PageLayout, RenderMode, ScaleMode, Update, frame_rate_from_interval,
    is_incomplete_bgra,
};
use omasium_engine::ViewId;

use super::a11y_view::PageA11yBridge;
use super::engine;
use super::page_input::{
    self, PAGE_KEY_CONTEXT, PageCopy, PageCut, PagePaste, PagePastePlain, PageRedo, PageSelectAll,
    PageUndo,
};
use super::shell::archive::{ArchiveScope, query_archive_entries};
use super::shell::cef_engine::{
    EngineEffect, store_to_wire_shield_mode, wire_to_store_shield_mode,
};
use super::shell::host_protocol::{
    ContextMenuEditAction, HelperExtensionEvent, HelperMessage, HelperPacket, HostCommand,
    ShieldMode as WireShieldMode,
};
use super::shell::layout::{ChromeLayout, ChromeLayoutInput, compute_chrome_layout};
use super::shell::origin::host_from_url;
use super::shell::panel::{ReaderOutlineSummary, RightPanelInfo, config_shield_to_store};
use super::shell::shortcuts::{FocusRegion, is_shell_shortcut};
use super::shell::views::{OverlayKind, pointer_button};
use super::{RenderPreference, Shell, Theme};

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

/// Lightweight snapshot of a detached `TabSurface`'s view metadata transferred
/// across windows without reloading the backing `omasium-cef` browser (`Wave C`).
#[derive(Clone)]
pub(super) struct DetachedSurfaceSnapshot {
    pub(super) view_id: ViewId,
    pub(super) document: u64,
    pub(super) layout_revision: u64,
    pub(super) title: String,
    pub(super) back: bool,
    pub(super) forward: bool,
    pub(super) busy: bool,
    pub(super) zoom_level: f64,
    pub(super) mode: RenderMode,
    pub(super) favicon: Option<Arc<gpui::Image>>,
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

pub(crate) fn touch_phase(phase: TouchPhase) -> GesturePhase {
    match phase {
        TouchPhase::Started => GesturePhase::Began,
        TouchPhase::Moved => GesturePhase::Changed,
        TouchPhase::Ended => GesturePhase::Ended,
        TouchPhase::Cancelled => GesturePhase::Cancelled,
    }
}

fn producer_message_session(msg: &ProducerMessage) -> SessionId {
    match msg {
        ProducerMessage::PoolAllocate(alloc) => alloc.session,
        ProducerMessage::FrameReady(frame) => frame.session,
        ProducerMessage::ProducerCongested { session, .. }
        | ProducerMessage::PoolDestroy { session, .. }
        | ProducerMessage::AcceleratedUnavailable { session, .. } => *session,
    }
}

/// Process-wide registry of live shared `omasium-cef` helpers (`Astra P1 #11`).
///
/// Storing `Weak<SharedHost>` means every Browser, Peek, and PiP window in the
/// process attaches to the same persistent Chromium helper (sharing logins,
/// cookies, caches, and GPU context), while the helper still shuts down and
/// reaps automatically the instant the final window closes.
#[derive(Default)]
struct AppCefHost {
    accelerated: Option<Weak<SharedHost>>,
    software: Option<Weak<SharedHost>>,
}

impl AppCefHost {
    fn slot(&self, mode: RenderMode) -> Option<&Weak<SharedHost>> {
        match mode {
            RenderMode::Accelerated => self.accelerated.as_ref(),
            RenderMode::Software => self.software.as_ref(),
        }
    }

    fn set_slot(&mut self, mode: RenderMode, host: Weak<SharedHost>) {
        match mode {
            RenderMode::Accelerated => self.accelerated = Some(host),
            RenderMode::Software => self.software = Some(host),
        }
    }
}

impl gpui::Global for AppCefHost {}

static NEXT_SHARED_HOST_CLIENT_ID: AtomicU64 = AtomicU64::new(1);

struct ClientControlQueueState {
    events: VecDeque<engine::HostMessage>,
    latest_paints: HashMap<u64, engine::HostMessage>,
    closed: bool,
}

/// Per-window coalescing mailbox for helper control messages (`Astra P1`).
///
/// Preserves every lifecycle/navigation/UI event in strict FIFO order while
/// coalescing software `Update::Paint` buffers to at most one unread frame per
/// `view_id`, preventing unbounded RAM growth when a window stalls in software mode.
struct ClientControlMailbox {
    state: Mutex<ClientControlQueueState>,
    wake_tx: async_channel::Sender<()>,
}

struct ClientControlReceiver {
    mailbox: Arc<ClientControlMailbox>,
    wake_rx: async_channel::Receiver<()>,
}

impl ClientControlMailbox {
    fn channel() -> (Arc<Self>, ClientControlReceiver) {
        let (wake_tx, wake_rx) = async_channel::bounded(1);
        let mailbox = Arc::new(Self {
            state: Mutex::new(ClientControlQueueState {
                events: VecDeque::new(),
                latest_paints: HashMap::new(),
                closed: false,
            }),
            wake_tx,
        });
        let receiver = ClientControlReceiver {
            mailbox: Arc::clone(&mailbox),
            wake_rx,
        };
        (mailbox, receiver)
    }

    fn push(&self, msg: engine::HostMessage) {
        {
            let mut guard = self.state.lock().unwrap();
            if guard.closed {
                return;
            }
            match &msg.packet {
                HelperPacket::Core(HelperMessage::ViewEvent { view_id, event })
                    if matches!(event.kind, Update::Paint { .. }) =>
                {
                    guard.latest_paints.insert(*view_id, msg);
                }
                HelperPacket::Core(HelperMessage::ViewEvent { view_id, event })
                    if matches!(
                        event.kind,
                        Update::Committed(_) | Update::Failed(_) | Update::RendererExited(_)
                    ) =>
                {
                    guard.latest_paints.remove(view_id);
                    guard.events.push_back(msg);
                }
                HelperPacket::Core(HelperMessage::ViewClosed { view_id }) => {
                    guard.latest_paints.remove(view_id);
                    guard.events.push_back(msg);
                }
                HelperPacket::Core(_) | HelperPacket::Extended(_) => {
                    guard.events.push_back(msg);
                }
            }
        }
        let _ = self.wake_tx.try_send(());
    }

    fn close(&self) {
        self.state.lock().unwrap().closed = true;
        let _ = self.wake_tx.try_send(());
    }

    fn drain_now(&self) -> Vec<engine::HostMessage> {
        let mut guard = self.state.lock().unwrap();
        let mut out = Vec::with_capacity(guard.events.len() + guard.latest_paints.len());
        while let Some(msg) = guard.events.pop_front() {
            out.push(msg);
        }
        for (_, paint) in guard.latest_paints.drain() {
            out.push(paint);
        }
        out
    }
}

impl ClientControlReceiver {
    async fn recv_batch(&self) -> Option<Vec<engine::HostMessage>> {
        loop {
            let batch = self.mailbox.drain_now();
            if !batch.is_empty() {
                return Some(batch);
            }
            if self.mailbox.state.lock().unwrap().closed {
                return None;
            }
            if self.wake_rx.recv().await.is_err() {
                let batch = self.mailbox.drain_now();
                return (!batch.is_empty()).then_some(batch);
            }
        }
    }
}

struct WindowHostEndpoint {
    control_mailbox: Arc<ClientControlMailbox>,
    frame_tx: Option<async_channel::Sender<ProducerMessage>>,
    views: BTreeSet<u64>,
}

#[derive(Default)]
struct HostRouter {
    clients: BTreeMap<u64, WindowHostEndpoint>,
    view_owner: BTreeMap<u64, u64>,
}

impl HostRouter {
    fn register_client(
        &mut self,
        control_mailbox: Arc<ClientControlMailbox>,
        frame_tx: Option<async_channel::Sender<ProducerMessage>>,
    ) -> u64 {
        let id = NEXT_SHARED_HOST_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
        self.clients.insert(
            id,
            WindowHostEndpoint {
                control_mailbox,
                frame_tx,
                views: BTreeSet::new(),
            },
        );
        id
    }

    fn unregister_client(&mut self, client_id: u64) -> Vec<u64> {
        let Some(endpoint) = self.clients.remove(&client_id) else {
            return Vec::new();
        };
        let owned: Vec<u64> = endpoint.views.into_iter().collect();
        for vid in &owned {
            if self.view_owner.get(vid) == Some(&client_id) {
                self.view_owner.remove(vid);
            }
        }
        owned
    }

    fn bind_view(&mut self, view_id: u64, client_id: u64) {
        if let Some(prev) = self.view_owner.insert(view_id, client_id)
            && prev != client_id
            && let Some(prev_ep) = self.clients.get_mut(&prev)
        {
            prev_ep.views.remove(&view_id);
        }
        if let Some(ep) = self.clients.get_mut(&client_id) {
            ep.views.insert(view_id);
        }
    }

    fn unbind_view(&mut self, view_id: u64, client_id: u64) {
        if self.view_owner.get(&view_id) == Some(&client_id) {
            self.view_owner.remove(&view_id);
        }
        if let Some(ep) = self.clients.get_mut(&client_id) {
            ep.views.remove(&view_id);
        }
    }
}

type SharedAccelUnavailable = Arc<Mutex<Option<(String, Vec<String>)>>>;

struct SharedHost {
    mode: RenderMode,
    session: Arc<engine::HostSession>,
    accelerated_unavailable: SharedAccelUnavailable,
    projected_native_hosts: usize,
    router: Arc<Mutex<HostRouter>>,
    closed: Arc<AtomicBool>,
}

impl SharedHost {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn current_accelerated_unavailable(&self) -> Option<(String, Vec<String>)> {
        self.accelerated_unavailable.lock().unwrap().clone()
    }

    fn attach(
        self: &Arc<Self>,
    ) -> (
        u64,
        ClientControlReceiver,
        Option<async_channel::Receiver<ProducerMessage>>,
    ) {
        let (control_mailbox, control_rx) = ClientControlMailbox::channel();
        let (frame_tx, frame_rx) = if self.mode == RenderMode::Accelerated {
            let (tx, rx) = async_channel::unbounded();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let client_id = self
            .router
            .lock()
            .unwrap()
            .register_client(control_mailbox, frame_tx);
        (client_id, control_rx, frame_rx)
    }
}

/// Per-window attachment to the shared app-level `omasium-cef` helper process.
pub(super) struct LiveHost {
    shared: Arc<SharedHost>,
    client_id: u64,
    session: Arc<engine::HostSession>,
    // Dropping these tasks disconnects stale control and frame notifications
    // before a replacement helper can start numbering views/documents anew.
    _listener: Task<()>,
    _frame_listener: Option<Task<()>>,
    _release_listener: Option<Task<()>>,
    release_wake_tx: Option<async_channel::Sender<()>>,
    mode: RenderMode,
    target_fps: u32,
    accelerated_unavailable: Option<(String, Vec<String>)>,
    synced_shield_hosts: BTreeSet<String>,
}

impl Drop for LiveHost {
    fn drop(&mut self) {
        let owned_views = self
            .shared
            .router
            .lock()
            .unwrap()
            .unregister_client(self.client_id);
        // Close only this window's views inside the shared helper; the helper itself
        // stays alive for sibling windows until the final `Arc<SharedHost>` drops.
        if !self.shared.is_closed() {
            for view_id in owned_views {
                self.session.send(&HostCommand::CloseView {
                    view_id,
                    forced: true,
                });
            }
        }
    }
}

/// Typed alias for the live `omasium-cef` helper host bridge.
#[allow(dead_code)]
pub(super) type WebHost = LiveHost;

#[allow(dead_code)]
impl LiveHost {
    pub(super) fn bind_view(&self, view_id: ViewId) {
        self.shared
            .router
            .lock()
            .unwrap()
            .bind_view(view_id.raw(), self.client_id);
    }

    pub(super) fn unbind_view(&self, view_id: ViewId) {
        self.shared
            .router
            .lock()
            .unwrap()
            .unbind_view(view_id.raw(), self.client_id);
    }

    pub(super) fn send_command(&self, command: &HostCommand) {
        self.session.send(command);
    }

    pub(super) fn set_default_shield_mode(&self, mode: WireShieldMode) {
        self.session
            .send(&HostCommand::SetDefaultShieldMode { mode });
    }

    pub(super) fn set_host_shield_mode(&mut self, host: impl Into<String>, mode: WireShieldMode) {
        let host = host.into().trim().to_ascii_lowercase();
        if host.is_empty() {
            return;
        }
        self.synced_shield_hosts.insert(host.clone());
        self.session
            .send(&HostCommand::SetHostShieldMode { host, mode });
    }

    pub(super) fn allow_shield_host(&self, host: impl Into<String>, on_site: impl Into<String>) {
        let host = host.into().trim().to_ascii_lowercase();
        let on_site = on_site.into().trim().to_ascii_lowercase();
        if host.is_empty() || on_site.is_empty() {
            return;
        }
        self.session
            .send(&HostCommand::AllowShieldHost { host, on_site });
    }

    pub(super) fn zap_selector(
        &self,
        view_id: ViewId,
        host: impl Into<String>,
        selector: impl Into<String>,
    ) {
        self.session.send(&HostCommand::ZapSelector {
            view_id: view_id.raw(),
            host: host.into(),
            selector: selector.into(),
        });
    }

    pub(super) fn undo_zap_selector(&self, view_id: ViewId) {
        self.session.send(&HostCommand::UndoZapSelector {
            view_id: view_id.raw(),
        });
    }

    pub(super) fn query_shield_log(&self, view_id: ViewId) {
        self.session.send(&HostCommand::QueryShieldLog {
            view_id: view_id.raw(),
        });
    }

    pub(super) fn configure_downloads(
        &self,
        download_dir: impl Into<String>,
        write_origin_xattr: bool,
    ) {
        self.session.send(&HostCommand::ConfigureDownloads {
            download_dir: download_dir.into(),
            write_origin_xattr,
        });
    }

    pub(super) fn pause_download(&self, download_id: u32) {
        self.session
            .send(&HostCommand::PauseDownload { download_id });
    }

    pub(super) fn resume_download(&self, download_id: u32) {
        self.session
            .send(&HostCommand::ResumeDownload { download_id });
    }

    pub(super) fn cancel_download(&self, download_id: u32) {
        self.session
            .send(&HostCommand::CancelDownload { download_id });
    }

    pub(super) fn set_tab_muted(&self, view_id: ViewId, muted: bool) {
        self.session.send(&HostCommand::SetTabMuted {
            view_id: view_id.raw(),
            muted,
        });
    }

    pub(super) fn set_view_privacy(&self, view_id: ViewId, is_private: bool) {
        self.session.send(&HostCommand::SetViewPrivacy {
            view_id: view_id.raw(),
            is_private,
        });
    }

    pub(super) fn webauthn_resolve(
        &self,
        view_id: ViewId,
        request_id: String,
        response_json: String,
    ) {
        self.session.send(&HostCommand::WebAuthnResolve {
            request_id,
            view_id: view_id.raw(),
            response_json,
        });
    }

    pub(super) fn webauthn_reject(
        &self,
        view_id: ViewId,
        request_id: String,
        dom_error_name: String,
        message: String,
    ) {
        self.session.send(&HostCommand::WebAuthnReject {
            request_id,
            view_id: view_id.raw(),
            dom_error_name,
            message,
        });
    }

    pub(super) fn webauthn_fallback_to_chromium(&self, view_id: ViewId, request_id: String) {
        self.session.send(&HostCommand::WebAuthnFallbackToChromium {
            request_id,
            view_id: view_id.raw(),
        });
    }

    pub(super) fn context_menu_action(&self, view_id: ViewId, action: ContextMenuEditAction) {
        self.session.send(&HostCommand::ContextMenuAction {
            view_id: view_id.raw(),
            action,
        });
    }

    pub(super) fn set_color_scheme(&self, dark: bool, background_rgb: u32) {
        self.session.send(&HostCommand::SetColorScheme {
            dark,
            background_rgb: background_rgb & 0x00FF_FFFF,
        });
    }

    pub(super) fn extract_dom_snapshot(&self, view_id: ViewId, request_id: u64) {
        self.session.send(&HostCommand::ExtractDomSnapshot {
            view_id: view_id.raw(),
            request_id,
        });
    }

    pub(super) fn fetch_reader_image(&self, view_id: ViewId, request_id: u64, url: String) {
        self.session.send(&HostCommand::FetchReaderImage {
            view_id: view_id.raw(),
            request_id,
            url,
        });
    }

    pub(crate) fn sender(&self) -> crate::engine::HostSender {
        self.session.sender()
    }
}

/// Dedicated GPUI view entity for a single web surface's painted canvas (`Astra P1 #3`).
///
/// Steady-state 120 Hz web frames, popup repaints, and cursor changes notify only
/// this entity rather than the parent `Shell`, allowing cached chrome entities
/// (`TopBarView`, `LeftRailView`, `RightPanelView`) to reuse prepaint/paint work.
pub(super) struct WebCanvasView {
    shell: WeakEntity<Shell>,
    view_id: ViewId,
    focused_flag: std::rc::Rc<std::cell::Cell<bool>>,
}

impl Render for WebCanvasView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(shell_entity) = self.shell.upgrade() else {
            return div().size_full().into_any_element();
        };
        let vid = self.view_id;
        let is_focused_pane = self.focused_flag.get();
        let (page_input, popup_image, popup_tracker, cursor, geometry_cell, bindings_cell) = {
            let shell = shell_entity.read(cx);
            let Some(view) = shell.views.get(&vid) else {
                return div().size_full().into_any_element();
            };
            (
                shell.page_input.clone(),
                view.popup_surface_image(),
                view.popup,
                gpui_cursor(view.cursor),
                view.a11y.geometry_cell(),
                view.a11y.bindings_cell(),
            )
        };
        let shell = self.shell.clone();
        let a11y_shell = shell.clone();
        let move_shell = shell.clone();
        let up_shell = shell.clone();
        let exit_shell = shell.clone();

        canvas(
            move |bounds, window, cx| {
                let measured = page_bounds_from_gpui(bounds);
                let scale = window.scale_factor();
                PageA11yBridge::record_measured_bounds(&geometry_cell, bounds, scale);
                let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                let snapshot = shell
                    .update(cx, |shell, cx| {
                        let frame = shell.measure_view(vid, measured, scale, window, cx)?;
                        let view = shell.views.get(&vid)?;
                        Some((frame, view.geometry(), view.surface.is_geometry_synced()))
                    })
                    .ok()
                    .flatten();
                (hitbox, snapshot)
            },
            move |bounds, (hitbox, snapshot), window, cx| {
                if is_focused_pane && window.is_a11y_active() {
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
                if is_focused_pane {
                    page_input::register_input_handler(
                        &page_input,
                        slot,
                        snapshot.frame.meta.layout_revision,
                        window,
                        cx,
                    );
                }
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
                        let drawn = gpui_bounds(placed.window_drawn_bounds(geom_snapshot.snapped));
                        let clipped = gpui_bounds(placed.window_clip_bounds(geom_snapshot.snapped))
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

                let move_hitbox = hitbox.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    let hovered = move_hitbox.is_hovered(window);
                    let _ = move_shell.update(cx, |this, cx| {
                        this.handle_window_mouse_move_for_view(vid, event, hovered, cx);
                    });
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    let consumed = up_shell
                        .update(cx, |this, cx| {
                            this.handle_window_mouse_up_for_view(vid, event, window, cx)
                        })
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
                        this.handle_window_mouse_exit_for_view(vid, event, cx);
                    });
                });
            },
        )
        .size_full()
        .into_any_element()
    }
}

/// Per-tab web surface and input/a11y runtime state keyed by [`ViewId`].
pub(super) struct TabSurface {
    mode: RenderMode,
    hidden: bool,
    surface: SurfaceState,
    canvas_view: Entity<WebCanvasView>,
    focused_flag: std::rc::Rc<std::cell::Cell<bool>>,
    image: Option<Arc<RenderImage>>,
    gpu_consumer: Option<OwnedFrameConsumer>,
    gpu_token: Option<GpuSurfaceToken>,
    // Retains the previous same-document GPU frame across resize ticks so GPUI
    // clips it smoothly until the new geometry's first frame arrives; cleared
    // immediately on navigation commit, tab hide (E4), error, device loss, or close.
    retained_gpu_token: Option<GpuSurfaceToken>,
    popup_gpu_consumer: Option<OwnedFrameConsumer>,
    popup_gpu_token: Option<GpuSurfaceToken>,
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
    pub(super) title: String,
    busy: bool,
    back: bool,
    forward: bool,
    started: Instant,
    a11y: PageA11yBridge,
}

impl TabSurface {
    pub(super) fn document_id(&self) -> u64 {
        self.surface.document
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        view_id: ViewId,
        layout: PageLayout,
        mode: RenderMode,
        initially_hidden: bool,
        surface_registry: Option<&Arc<gpui_renderer_wgpu::ExternalSurfaceRegistry>>,
        release_wake_tx: Option<&async_channel::Sender<()>>,
        host_unavailable: Option<(String, Vec<String>)>,
        cx: &mut Context<Shell>,
    ) -> Self {
        let focused_flag = std::rc::Rc::new(std::cell::Cell::new(!initially_hidden));
        let shell_weak = cx.entity().downgrade();
        let canvas_flag = std::rc::Rc::clone(&focused_flag);
        let canvas_view = cx.new(move |_| WebCanvasView {
            shell: shell_weak,
            view_id,
            focused_flag: canvas_flag,
        });
        let session_id = SessionId(view_id.raw());
        let geometry_rev = GeometryRevision(layout.revision);
        let mut gpu_consumer = None;
        let mut popup_gpu_consumer = None;
        let mut accelerated_unavailable = host_unavailable;

        if mode == RenderMode::Accelerated {
            if let Some(registry) = surface_registry {
                let mut consumer = OwnedFrameConsumer::new(
                    Arc::clone(registry),
                    session_id,
                    SurfaceKind::MainPage,
                    geometry_rev,
                );
                let mut popup_consumer = OwnedFrameConsumer::new(
                    Arc::clone(registry),
                    session_id,
                    SurfaceKind::Popup,
                    GeometryRevision(0),
                );
                if let Some(tx) = release_wake_tx {
                    let tx = tx.clone();
                    let waker: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                        let _ = tx.try_send(());
                    });
                    consumer.set_release_waker(Arc::clone(&waker));
                    popup_consumer.set_release_waker(waker);
                }
                if initially_hidden {
                    consumer.set_visible(false);
                }
                if accelerated_unavailable.is_none()
                    && let AcceleratedStatus::Unavailable {
                        reason,
                        missing_guarantees,
                    } = consumer.status()
                {
                    eprintln!("omasium: accelerated surface unavailable · {reason}");
                    accelerated_unavailable = Some((reason, missing_guarantees));
                }
                gpu_consumer = Some(consumer);
                popup_gpu_consumer = Some(popup_consumer);
            } else if accelerated_unavailable.is_none() {
                let reason = "GPUI wgpu renderer registry is not initialized".to_string();
                eprintln!("omasium: accelerated surface unavailable · {reason}");
                accelerated_unavailable = Some((
                    reason,
                    vec!["No active gpui_renderer_wgpu ExternalSurfaceRegistry".into()],
                ));
            }
        }

        Self {
            mode,
            hidden: initially_hidden,
            surface: SurfaceState::new(layout),
            canvas_view,
            focused_flag,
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
        }
    }

    pub(super) fn geometry(&self) -> PageGeometry {
        self.surface.layout
    }

    pub(super) fn back_state(&self) -> bool {
        self.back
    }

    pub(super) fn forward_state(&self) -> bool {
        self.forward
    }

    pub(super) fn busy_state(&self) -> bool {
        self.busy
    }

    pub(super) fn a11y_state(&self) -> &A11yDocumentState {
        self.a11y.document_state()
    }

    pub(crate) fn current_frame_image(&self) -> Option<Arc<RenderImage>> {
        self.gpu_token
            .as_ref()
            .or(self.retained_gpu_token.as_ref())
            .map(GpuSurfaceToken::image)
            .or_else(|| self.image.clone())
    }

    pub(super) fn suppress_pointer_until_release(&mut self, button: PointerButton) {
        self.pointer.suppress_until_release(button);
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

    fn clear_surface(&mut self, host: Option<&LiveHost>, window: &mut Window) {
        self.surface.presented = None;
        self.release_pending_future_frame(host);
        self.set_image(None, window);
        self.set_gpu_token(None, window);
        self.set_retained_gpu_token(None, window);
    }

    fn release_pending_future_frame(&mut self, host: Option<&LiveHost>) {
        if let Some(frame) = self.pending_future_frame.take()
            && let Some(host) = host
        {
            host.session
                .send_frame_control(&ConsumerMessage::SlotReleased {
                    session: frame.session,
                    pool: frame.pool,
                    slot: frame.slot,
                    sequence: frame.sequence,
                });
        }
    }

    fn flush_frame_control(&mut self, host: Option<&LiveHost>) {
        let Some(host) = host else {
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
                    host.session
                        .send_frame_control(&ConsumerMessage::Capabilities(caps));
                }
                host.session.send_frame_control(msg);
            }
        }
        if let Some(popup_consumer) = &mut self.popup_gpu_consumer {
            for msg in &popup_consumer.drain_outgoing() {
                host.session.send_frame_control(msg);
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

    fn fail(
        &mut self,
        tab_num: usize,
        error: String,
        host: Option<&LiveHost>,
        window: &mut Window,
    ) {
        eprintln!(
            "omasium: tab {tab_num} document {} · {error}",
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
        self.release_pending_future_frame(host);
        self.set_image(None, window);
        self.set_gpu_token(None, window);
        self.set_retained_gpu_token(None, window);
        self.a11y.clear();
    }

    fn presented_frame(&self) -> Option<PresentedFrame> {
        if self.hidden || !self.surface.can_display_retained() {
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
    pub(super) fn chrome_layout(&self, window: &Window) -> ChromeLayout {
        let win = window.viewport_size();
        let split_pane_active = self
            .controller
            .state()
            .window(self.controller.window_id())
            .is_some_and(|w| matches!(w.slot, Some(omasium_core::ContentSlot::Split { .. })));
        compute_chrome_layout(ChromeLayoutInput {
            window_width: f32::from(win.width),
            window_height: f32::from(win.height),
            rail_open: !self.controller.rail_folded(),
            right_panel_open: self.right_panel.open,
            right_panel_width: self.right_panel.width,
            right_panel_maximized: self.right_panel.maximized,
            panel_dock_mode: self.right_panel.dock_mode,
            previous_right_presentation: self.right_panel.last_presentation,
            split_pane_active,
            fullscreen: self.chrome.fullscreen,
            fullscreen_bar_revealed: self.chrome.fullscreen_bar_revealed,
            ultra_narrow_active_side: self.chrome.ultra_narrow_active_side,
        })
    }

    pub(super) fn active_view(&self) -> Option<&TabSurface> {
        let vid = self.controller.active_view_id()?;
        self.views.get(&vid)
    }

    pub(super) fn active_view_mut(&mut self) -> Option<&mut TabSurface> {
        let vid = self.controller.active_view_id()?;
        self.views.get_mut(&vid)
    }

    pub(super) fn active_view_error(&self) -> Option<String> {
        if let Some(view) = self.active_view()
            && let Some(err) = &view.surface.error
        {
            return Some(err.clone());
        }
        if let Some(tab) = self.controller.active_tab()
            && tab.crashed
            && tab.view_id.is_none()
        {
            return Some(
                self.last_disconnect_error
                    .clone()
                    .unwrap_or_else(|| "Browser engine disconnected".into()),
            );
        }
        None
    }

    pub(super) fn active_busy(&self) -> bool {
        self.active_view().is_some_and(|v| v.busy)
    }

    pub(super) fn active_a11y_snapshot(&self) -> (u64, usize) {
        if let Some(view) = self.active_view() {
            (
                view.surface.document,
                view.a11y.document_state().node_count(),
            )
        } else {
            (0, 0)
        }
    }

    pub(super) fn active_a11y_state(&self) -> Option<&A11yDocumentState> {
        self.active_view().map(|v| v.a11y.document_state())
    }

    pub(super) fn active_right_panel_info(&self, cx: &gpui::App) -> RightPanelInfo {
        let tab = self.controller.active_tab();
        let view = self.active_view();
        let url = self.committed_address().to_owned();
        let host = host_from_url(&url);
        let cfg = self.config_manager.config();
        let live_shield = self.controller.active_shield_snapshot().cloned();
        let (shield_mode, shield_has_override) = if !host.is_empty()
            && let Some(rec) = self.controller.persisted_shield_override(&host)
        {
            (rec.mode, true)
        } else if let Some(rule) = cfg.sites.get(&host)
            && let Some(site_mode) = rule.shield
        {
            (config_shield_to_store(site_mode), true)
        } else if let Some(ref snap) = live_shield {
            (wire_to_store_shield_mode(snap.mode), false)
        } else {
            (config_shield_to_store(cfg.shield.mode), false)
        };
        let vault_backend_label = self.cached_vault_summary();
        let site_passthrough_summary = if self.is_ctrl_k_passthrough_active() {
            "Ctrl K passed to site".into()
        } else {
            cfg.sites
                .get(&host)
                .filter(|r| !r.passthrough.is_empty())
                .map(|r| format!("Key passthrough: {}", r.passthrough.join(", ")))
                .unwrap_or_else(|| "Standard browser shortcuts".into())
        };
        let reader_outline = self.active_reader_state().map(|r| ReaderOutlineSummary {
            headings: r.result.report.headings.clone(),
            selected_heading: r.selected_heading,
            adapter: r.result.report.adapter.as_str(),
            confidence: r.result.report.confidence,
            word_count: r.result.report.word_count,
            reading_time_min: r.result.report.reading_time_min,
            stripped_nodes: r.result.report.stripped_nodes,
            omitted_frames: r.result.report.omitted_cross_origin_frames.len(),
            is_offline: r.is_offline_file(),
            cef_hidden: r.cef_hidden,
        });
        let frame_info = match view {
            Some(v) => format!(
                "{} · {} Hz",
                match v.mode {
                    RenderMode::Accelerated => "GPU DMA-BUF",
                    RenderMode::Software => "Software",
                },
                self.host.as_ref().map_or(60, |h| h.target_fps)
            ),
            None => "Native GPUI".into(),
        };
        let active_surface = self.right_panel.active_surface;
        let is_about = active_surface
            == super::shell::panel::RightPanelSurface::Tab(omasium_config::PanelTab::About);
        let is_note = active_surface
            == super::shell::panel::RightPanelSurface::Tab(omasium_config::PanelTab::Note);
        let is_read = active_surface
            == super::shell::panel::RightPanelSurface::Tab(omasium_config::PanelTab::Read);
        let is_saved = active_surface
            == super::shell::panel::RightPanelSurface::Tab(omasium_config::PanelTab::Saved);
        let is_history = active_surface == super::shell::panel::RightPanelSurface::History;
        let is_downloads = active_surface == super::shell::panel::RightPanelSurface::Downloads;

        let read_query = if is_read {
            self.read_filter.read(cx).value().to_string()
        } else {
            String::new()
        };
        let history_query = if is_history {
            self.history_filter.read(cx).value().to_string()
        } else {
            String::new()
        };
        let downloads_query = if is_downloads {
            self.downloads_filter.read(cx).value().to_string()
        } else {
            String::new()
        };
        let now_wall_ms = self.now_wall_ms() as i64;
        let live_downloads: Vec<_> = self
            .controller
            .live_downloads()
            .into_iter()
            .cloned()
            .collect();
        let persisted_downloads = if is_downloads {
            self.controller.downloads()
        } else {
            Vec::new()
        };
        let visited_entries = if !is_history || tab.is_some_and(|t| t.is_private) {
            Vec::new()
        } else {
            let fallback_visits = self.controller.recent_visits(60);
            query_archive_entries(
                ArchiveScope::Visited,
                &history_query,
                self.controller.store(),
                &self.notes_store,
                &fallback_visits,
                &persisted_downloads,
                &live_downloads,
            )
        };
        let site_routing_rule = if is_about
            && !host.is_empty()
            && (url.starts_with("http://") || url.starts_with("https://"))
        {
            let store = omasium_routing::RoutingTomlStore::new(
                self.config_manager.config_dir().join("routing.toml"),
            );
            store
                .load_rules()
                .ok()
                .and_then(|rules| {
                    rules.into_iter().find(|r| {
                        r.host
                            .as_deref()
                            .is_some_and(|h| h.eq_ignore_ascii_case(&host))
                    })
                })
                .map(|r| format!("Always → {}", r.workspace))
        } else {
            None
        };
        RightPanelInfo {
            title: view
                .filter(|v| !v.title.is_empty())
                .map(|v| v.title.clone())
                .or_else(|| tab.map(|t| t.title.clone()))
                .unwrap_or_default(),
            url,
            profile: self.controller.active_profile_name(),
            workspace: self.controller.workspace_chip_label(),
            is_private: tab.is_some_and(|t| t.is_private),
            is_pinned: tab.is_some_and(|t| t.is_pinned()),
            is_bookmarked: (is_about || is_saved) && self.is_active_bookmarked_live(),
            has_note: self.active_has_note(),
            can_go_back: view.is_some_and(|v| v.back),
            can_go_forward: view.is_some_and(|v| v.forward),
            document: view.map_or(0, |v| v.surface.document),
            tab_count: self.controller.tab_count(),
            frame_info,
            geometry: view.map(TabSurface::geometry),
            popup: view.and_then(|v| v.popup.placement(&v.geometry())),
            cursor: view.map_or(CursorKind::Default, |v| v.cursor),
            captured: view.is_some_and(|v| v.pointer.is_captured()),
            shield_mode,
            shield_has_override,
            shield_snapshot: live_shield,
            vault_backend_label,
            site_passthrough_summary,
            site_routing_rule,
            reader_outline,
            reading_items: if is_read {
                self.list_reading_items_live()
            } else {
                Vec::new()
            },
            bookmarks: if is_saved {
                self.list_bookmarks_live()
            } else {
                Vec::new()
            },
            bookmark_folders: if is_saved {
                self.controller.bookmark_folders()
            } else {
                Vec::new()
            },
            active_bookmark: if is_about || is_saved {
                self.controller.active_bookmark_record()
            } else {
                None
            },
            note_text: if is_note {
                self.note_textarea.read(cx).value().to_string()
            } else {
                String::new()
            },
            read_query,
            saved_query: if is_saved {
                self.saved_filter.read(cx).value().to_string()
            } else {
                String::new()
            },
            history_query,
            downloads_query,
            now_wall_ms,
            visited_entries,
            live_downloads,
            persisted_downloads,
            devtools_open: self
                .devtools_drawer
                .is_some_and(|d| self.controller.active_view_id() == Some(d.target_view_id)),
            profiles: if is_about {
                self.controller.profiles()
            } else {
                Vec::new()
            },
            workspace_assigned_profile_id: self.controller.active_workspace_assigned_profile_id(),
            active_workspace_is_named: self.controller.active_workspace_id().is_some(),
            site_permissions: if is_about {
                self.controller.site_permissions_for_active_origin().2
            } else {
                Vec::new()
            },
            memory_status: self.controller.memory_status(),
            active_tab_memory: if is_about {
                self.controller.active_tab_memory_explanation()
            } else {
                None
            },
            extensions: self
                .extensions_manager
                .snapshot(tab.is_some_and(|t| t.is_private)),
            sync: self.sync_manager.snapshot(),
        }
    }

    pub(super) fn committed_address(&self) -> &str {
        if let Some(view) = self.active_view()
            && view.surface.document == 0
            && view.surface.error.is_none()
        {
            return "";
        }
        self.controller
            .active_tab()
            .map(|t| t.current_url.as_str())
            .unwrap_or("omasium://start")
    }

    pub(super) fn sync_window_title(&self, window: &mut Window) {
        if let Some(view) = self.active_view() {
            if view.title.is_empty() {
                window.set_window_title("omasium");
            } else {
                window.set_window_title(&format!("{} — omasium", view.title));
            }
            return;
        }
        match self.controller.active_page() {
            super::shell::cef_engine::Page::SurfaceTest => {
                window.set_window_title("GPU Surface Test — omasium");
            }
            super::shell::cef_engine::Page::About => {
                window.set_window_title("About — omasium");
            }
            _ => {
                window.set_window_title("omasium");
            }
        }
    }

    pub(super) fn sync_display_frame_rate(&mut self, window: &Window, cx: &gpui::App) {
        let raw_fps = frame_rate_from_interval(window.refresh_interval(cx));
        let Some(host) = &mut self.host else { return };
        let fps = if host.mode == RenderMode::Software {
            raw_fps.min(60)
        } else {
            raw_fps
        };
        if host.target_fps != fps {
            host.target_fps = fps;
            let sender = host.session.sender();
            for &vid in self.views.keys() {
                sender.send_view(vid.raw(), Control::SetFrameRate(fps));
            }
        }
    }

    pub(super) fn focus_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_region = FocusRegion::Page;
        if self.is_active_tab_in_reader() {
            self.focus.focus(window, cx);
            return;
        }
        let page_ready = self
            .active_view()
            .is_some_and(|v| v.surface.error.is_none() && v.accelerated_unavailable.is_none())
            && self.active_view_error().is_none()
            && self.host.is_some();
        if page_ready {
            self.page_input.update(cx, |p, cx| p.focus_page(window, cx));
        } else {
            self.focus.focus(window, cx);
        }
    }

    /// Hide or restore the active tab's backing CEF view (`WasHidden`) for Native
    /// GPUI Reader Mode (`docs/reader.md` §3) with zero reload.
    pub(super) fn set_cef_view_hidden_for_reader(
        &mut self,
        view_id: ViewId,
        hidden: bool,
        window: &mut Window,
    ) {
        if hidden {
            let host_ref = self.host.as_ref();
            if let Some(view) = self.views.get_mut(&view_id) {
                view.hidden = true;
                view.scroll_inertia_task = None;
                view.kinetic.reset();
                view.clear_popup(window);
                let _ = view.pointer.on_overlay_opened();
                view.clear_surface(host_ref, window);
                if let Some(consumer) = &mut view.gpu_consumer {
                    consumer.set_visible(false);
                }
                view.flush_frame_control(host_ref);
            }
            if let Some(host) = &self.host {
                host.session.send(&HostCommand::SetHidden {
                    view_id: view_id.raw(),
                    hidden: true,
                });
            }
        } else {
            let current_bounds = self.chrome_layout(window).page_bounds;
            let scale = window.scale_factor();
            let resize_cmd;
            {
                let host_ref = self.host.as_ref();
                if let Some(view) = self.views.get_mut(&view_id) {
                    view.hidden = false;
                    resize_cmd = view.surface.measure(current_bounds, scale);
                    if let Some(layout) = resize_cmd
                        && let Some(consumer) = &mut view.gpu_consumer
                        && let Some(old) = consumer.set_geometry(GeometryRevision(layout.revision))
                    {
                        let _ = window.drop_image(old.image());
                    }
                    if let Some(consumer) = &mut view.gpu_consumer {
                        consumer.set_visible(true);
                    }
                    view.flush_frame_control(host_ref);
                } else {
                    resize_cmd = None;
                }
            }
            if let Some(layout) = resize_cmd {
                self.send_to_view(view_id, Control::Resize(layout));
            }
            if let Some(host) = &self.host {
                host.session.send(&HostCommand::SetHidden {
                    view_id: view_id.raw(),
                    hidden: false,
                });
            }
        }
    }

    pub(super) fn set_window_visible(&mut self, visible: bool) {
        if !visible {
            self.cancel_scroll_inertia();
        }
        let host_ref = self.host.as_ref();
        let mut visible_views = Vec::new();
        for (&vid, view) in &mut self.views {
            if view.hidden {
                continue;
            }
            if let Some(consumer) = &mut view.gpu_consumer {
                consumer.set_visible(visible);
                view.flush_frame_control(host_ref);
            }
            visible_views.push(vid);
        }
        if let Some(host) = &self.host {
            for vid in visible_views {
                host.session.send(&HostCommand::SetHidden {
                    view_id: vid.raw(),
                    hidden: !visible,
                });
            }
        }
    }

    pub(super) fn shutdown_all_views(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.page_input.update(cx, |p, _| p.detach_sink());
        self.bound_input_view = None;
        let host_ref = self.host.as_ref();
        for (_, mut view) in std::mem::take(&mut self.views) {
            view.a11y.clear();
            view.clear_popup(window);
            view.clear_surface(host_ref, window);
        }
        self.host.take();
    }

    fn ensure_host(
        &mut self,
        mode: RenderMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if let Some(host) = &self.host
            && host.mode == mode
            && !host.shared.is_closed()
        {
            return Ok(());
        }
        // If we are switching render mode (e.g. Vulkan -> GL Software fallback on Asahi M1)
        // or replacing an existing helper, snapshot every surviving web view first so we
        // can rehydrate them seamlessly into the newly spawned `omasium-cef` helper.
        struct SurvivingView {
            view_id: ViewId,
            route: omasium::Route,
            layout: PageLayout,
            hidden: bool,
            zoom_level: f64,
        }
        let mut surviving_views: Vec<SurvivingView> = Vec::new();
        if self.host.is_some() || !self.views.is_empty() {
            let old_host_ref = self.host.as_ref();
            self.page_input.update(cx, |p, _| p.detach_sink());
            self.bound_input_view = None;
            let devtools_vid = self.devtools_drawer.map(|d| d.devtools_view_id);
            for (vid, mut old_view) in std::mem::take(&mut self.views) {
                old_view.a11y.clear();
                old_view.clear_popup(window);
                old_view.clear_surface(old_host_ref, window);
                if Some(vid) == devtools_vid {
                    continue;
                }
                if let Some(route) = self.controller.view_current_route(vid) {
                    surviving_views.push(SurvivingView {
                        view_id: vid,
                        route,
                        layout: PageLayout::new(
                            1,
                            old_view.surface.layout.measured,
                            old_view.surface.layout.scale,
                        ),
                        hidden: old_view.hidden,
                        zoom_level: old_view.surface.zoom_level,
                    });
                }
            }
            self.host.take();
        }
        let raw_fps = frame_rate_from_interval(window.refresh_interval(cx));
        // Keep full 120 Hz on zero-copy GPU DMA-BUF; cap software CPU-copy fallback at 60 FPS
        // so 2x Retina displays never saturate CPU copying multi-megabyte frames 120 times/sec.
        let target_fps = if mode == RenderMode::Software {
            raw_fps.min(60)
        } else {
            raw_fps
        };
        let mut capabilities: Option<ConsumerCapabilities> = None;
        let mut accelerated_unavailable = None;
        let mut release_wake_tx = None;
        let mut release_wake_rx = None;

        if mode == RenderMode::Accelerated {
            if let Some(registry) = self.surface_registry.as_ref() {
                let caps = omasium::gpu_surface::to_consumer_capabilities(&registry.capabilities());
                if let Some(reason) = caps.unavailable_reason() {
                    let missing = caps.missing_guarantees.clone();
                    eprintln!("omasium: accelerated surface unavailable · {reason}");
                    accelerated_unavailable = Some((reason, missing));
                }
                capabilities = Some(caps);
                let (tx, rx) = async_channel::bounded::<()>(1);
                release_wake_tx = Some(tx);
                release_wake_rx = Some(rx);
            } else {
                let reason = "GPUI wgpu renderer registry is not initialized".to_string();
                eprintln!("omasium: accelerated surface unavailable · {reason}");
                accelerated_unavailable = Some((
                    reason,
                    vec!["No active gpui_renderer_wgpu ExternalSurfaceRegistry".into()],
                ));
            }
        }

        let theme = cx.global::<Theme>();
        let initial_dark = theme.is_dark();
        let initial_bg_rgb = theme.background & 0x00FF_FFFF;

        let existing_shared = cx
            .try_global::<AppCefHost>()
            .and_then(|g| g.slot(mode))
            .and_then(Weak::upgrade)
            .filter(|s| !s.is_closed());

        let (shared, is_fresh_host) = if let Some(shared) = existing_shared {
            (shared, false)
        } else {
            let is_private_launch = self.controller.is_private_workspace_active();
            let ext_plan = self
                .extensions_manager
                .build_cef_launch_plan(is_private_launch);
            let read_chromium_native_hosts = self
                .config_manager
                .config()
                .extensions
                .read_chromium_native_hosts;
            let (session, channels, projected_native_hosts) = engine::HostSession::start(
                mode,
                target_fps,
                initial_dark,
                initial_bg_rgb,
                capabilities,
                Some(&ext_plan),
                read_chromium_native_hosts,
            )
            .map_err(|err| err.to_string())?;
            let session = Arc::new(session);
            let router = Arc::new(Mutex::new(HostRouter::default()));
            let closed = Arc::new(AtomicBool::new(false));

            // Control pump: routes each `HostMessage` by `view_id` to its owning GPUI window's
            // coalescing `ClientControlMailbox`.
            let control_rx = channels.control;
            let control_router = Arc::clone(&router);
            let control_closed = Arc::clone(&closed);
            cx.background_executor()
                .spawn(async move {
                    while let Some(batch) = control_rx.recv_batch().await {
                        let mut routed: Vec<(Arc<ClientControlMailbox>, engine::HostMessage)> =
                            Vec::with_capacity(batch.len());
                        {
                            let guard = control_router.lock().unwrap();
                            for msg in batch {
                                let vid = msg.packet.route_view_id();
                                if let Some(&cid) = guard.view_owner.get(&vid)
                                    && let Some(ep) = guard.clients.get(&cid)
                                {
                                    routed.push((Arc::clone(&ep.control_mailbox), msg));
                                }
                            }
                        }
                        for (mailbox, msg) in routed {
                            mailbox.push(msg);
                        }
                    }
                    control_closed.store(true, Ordering::Release);
                    let mailboxes: Vec<_> = {
                        let mut guard = control_router.lock().unwrap();
                        let m = guard
                            .clients
                            .values()
                            .map(|ep| Arc::clone(&ep.control_mailbox))
                            .collect();
                        guard.clients.clear();
                        guard.view_owner.clear();
                        m
                    };
                    for mailbox in mailboxes {
                        mailbox.close();
                    }
                })
                .detach();

            let shared_accel_unavail = Arc::new(Mutex::new(accelerated_unavailable.clone()));

            // GPU frame pump: routes `ProducerMessage`s by `session` (`view_id`) to the
            // owning window's `WgpuAtlas` consumer, releasing frames for closed windows
            // immediately and recording sticky channel EOF (`Astra P1 #16`).
            if let Some(frame_rx) = channels.frames {
                let frame_router = Arc::clone(&router);
                let frame_closed = Arc::clone(&closed);
                let frame_session = Arc::downgrade(&session);
                let frame_unavail = Arc::clone(&shared_accel_unavail);
                cx.background_executor()
                    .spawn(async move {
                        while let Ok(msg) = frame_rx.recv().await {
                            let session_id = producer_message_session(&msg);
                            if session_id.0 == 0 {
                                if let ProducerMessage::AcceleratedUnavailable {
                                    reason,
                                    missing_guarantees,
                                    ..
                                } = msg
                                {
                                    *frame_unavail.lock().unwrap() =
                                        Some((reason.clone(), missing_guarantees.clone()));
                                    let targets: Vec<_> = {
                                        let guard = frame_router.lock().unwrap();
                                        guard
                                            .clients
                                            .values()
                                            .filter_map(|ep| ep.frame_tx.clone())
                                            .collect()
                                    };
                                    for tx in targets {
                                        let _ = tx
                                            .send(ProducerMessage::AcceleratedUnavailable {
                                                session: SessionId(0),
                                                reason: reason.clone(),
                                                missing_guarantees: missing_guarantees.clone(),
                                            })
                                            .await;
                                    }
                                }
                                continue;
                            }
                            let target = {
                                let guard = frame_router.lock().unwrap();
                                guard
                                    .view_owner
                                    .get(&session_id.0)
                                    .and_then(|cid| guard.clients.get(cid))
                                    .and_then(|ep| ep.frame_tx.clone())
                            };
                            if let Some(tx) = target {
                                if tx.send(msg).await.is_err() {
                                    // Window receiver dropped while in flight.
                                }
                            } else if let ProducerMessage::FrameReady(frame) = msg
                                && let Some(sess) = frame_session.upgrade()
                            {
                                sess.send_frame_control(&ConsumerMessage::SlotReleased {
                                    session: frame.session,
                                    pool: frame.pool,
                                    slot: frame.slot,
                                    sequence: frame.sequence,
                                });
                            }
                        }
                        if !frame_closed.load(Ordering::Acquire) {
                            let reason = "GPU frame channel closed unexpectedly".to_owned();
                            let missing = vec!["SCM_RIGHTS frame channel disconnected".to_owned()];
                            *frame_unavail.lock().unwrap() =
                                Some((reason.clone(), missing.clone()));
                            let targets: Vec<_> = {
                                let guard = frame_router.lock().unwrap();
                                guard
                                    .clients
                                    .values()
                                    .filter_map(|ep| ep.frame_tx.clone())
                                    .collect()
                            };
                            for tx in targets {
                                let _ = tx
                                    .send(ProducerMessage::AcceleratedUnavailable {
                                        session: SessionId(0),
                                        reason: reason.clone(),
                                        missing_guarantees: missing.clone(),
                                    })
                                    .await;
                            }
                        }
                    })
                    .detach();
            }

            let shared = Arc::new(SharedHost {
                mode,
                session,
                accelerated_unavailable: shared_accel_unavail,
                projected_native_hosts,
                router,
                closed,
            });
            if cx.try_global::<AppCefHost>().is_none() {
                cx.set_global(AppCefHost::default());
            }
            cx.update_global::<AppCefHost, _>(|global, _| {
                global.set_slot(mode, Arc::downgrade(&shared));
            });
            (shared, true)
        };

        self.extensions_manager
            .set_native_hosts_projected(shared.projected_native_hosts);
        self.extensions_manager.clear_restart_required();

        let (client_id, rx, frame_rx) = shared.attach();
        let listener = cx.spawn_in(window, async move |this, cx| {
            while let Some(batch) = rx.recv_batch().await {
                if this
                    .update_in(cx, |shell, window, cx| {
                        shell.update_host_batch(batch, window, cx)
                    })
                    .is_err()
                {
                    return;
                }
            }
            let _ = this.update_in(cx, |shell, window, cx| {
                shell.on_host_disconnected(window, cx);
            });
        });

        let frame_listener = frame_rx.map(|frame_rx| {
            cx.spawn_in(window, async move |this, cx| {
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
            })
        });

        let release_listener = release_wake_rx.map(|wake_rx| {
            cx.spawn_in(window, async move |this, cx| {
                while wake_rx.recv().await.is_ok() {
                    if this
                        .update_in(cx, |shell, window, cx| shell.flush_gpu_releases(window, cx))
                        .is_err()
                    {
                        return;
                    }
                }
            })
        });

        let effective_unavail =
            accelerated_unavailable.or_else(|| shared.current_accelerated_unavailable());
        let session = Arc::clone(&shared.session);
        self.host = Some(LiveHost {
            shared,
            client_id,
            session,
            _listener: listener,
            _frame_listener: frame_listener,
            _release_listener: release_listener,
            release_wake_tx,
            mode,
            target_fps,
            accelerated_unavailable: effective_unavail,
            synced_shield_hosts: BTreeSet::new(),
        });
        if is_fresh_host {
            self.replay_host_startup_state(initial_dark, initial_bg_rgb);
        }
        self.controller.set_live_lifecycle_ack_mode(true);
        if !surviving_views.is_empty() {
            let (wake_tx, host_unavail, host_fps) = {
                let host = self.host.as_ref().expect("host ensured");
                (
                    host.release_wake_tx.clone(),
                    host.accelerated_unavailable.clone(),
                    host.target_fps,
                )
            };
            let a11y_enabled = window.is_a11y_active();
            for sv in surviving_views {
                let mut surface = TabSurface::new(
                    sv.view_id,
                    sv.layout,
                    mode,
                    sv.hidden,
                    self.surface_registry.as_ref(),
                    wake_tx.as_ref(),
                    host_unavail.clone(),
                    cx,
                );
                surface.surface.zoom_level = sv.zoom_level;
                let _ = surface.a11y.sync_active(a11y_enabled);
                let route_host = host_from_url(sv.route.url());
                self.ensure_shield_override_synced_for_host(&route_host);
                let is_private = self.controller.view_is_private(sv.view_id);
                let profile_storage_key = self.controller.view_profile_storage_key(sv.view_id);
                if let Some(host) = &self.host {
                    host.bind_view(sv.view_id);
                    host.session.send(&HostCommand::CreateView {
                        view_id: sv.view_id.raw(),
                        route: sv.route,
                        layout: sv.layout,
                        target_fps: host_fps,
                        initially_hidden: sv.hidden,
                        a11y_enabled,
                        is_private,
                        profile_storage_key,
                    });
                    if is_private {
                        host.set_view_privacy(sv.view_id, true);
                    }
                    if sv.zoom_level.abs() > f64::EPSILON {
                        host.session
                            .sender()
                            .send_view(sv.view_id.raw(), Control::SetZoom(sv.zoom_level));
                    }
                }
                self.views.insert(sv.view_id, surface);
            }
            self.bind_page_input_for_active_view(window, cx);
        }
        Ok(())
    }

    /// Forward a typed [`HostCommand`] to the live `omasium-cef` helper if running.
    pub(super) fn send_host_command(&mut self, command: HostCommand) {
        let Some(host) = &mut self.host else {
            return;
        };
        match command {
            HostCommand::SetDefaultShieldMode { mode } => host.set_default_shield_mode(mode),
            HostCommand::SetHostShieldMode {
                host: site_host,
                mode,
            } => host.set_host_shield_mode(site_host, mode),
            HostCommand::AllowShieldHost {
                host: blocked,
                on_site,
            } => host.allow_shield_host(blocked, on_site),
            HostCommand::ZapSelector {
                view_id,
                host: site_host,
                selector,
            } => host.zap_selector(ViewId::new(view_id), site_host, selector),
            HostCommand::UndoZapSelector { view_id } => {
                host.undo_zap_selector(ViewId::new(view_id))
            }
            HostCommand::QueryShieldLog { view_id } => host.query_shield_log(ViewId::new(view_id)),
            HostCommand::ConfigureDownloads {
                download_dir,
                write_origin_xattr,
            } => host.configure_downloads(download_dir, write_origin_xattr),
            HostCommand::PauseDownload { download_id } => host.pause_download(download_id),
            HostCommand::ResumeDownload { download_id } => host.resume_download(download_id),
            HostCommand::CancelDownload { download_id } => host.cancel_download(download_id),
            HostCommand::SetTabMuted { view_id, muted } => {
                host.set_tab_muted(ViewId::new(view_id), muted)
            }
            HostCommand::SetViewPrivacy {
                view_id,
                is_private,
            } => host.set_view_privacy(ViewId::new(view_id), is_private),
            other => host.send_command(&other),
        }
    }

    /// Replay color scheme, download directory config, and persisted Shield overrides into a
    /// freshly spawned `omasium-cef` helper BEFORE any views exist (avoiding extra reloads).
    fn replay_host_startup_state(&mut self, initial_dark: bool, initial_bg_rgb: u32) {
        let cfg = self.config_manager.config().clone();
        let download_dir = omasium_library::expand_tilde(&cfg.downloads.dir)
            .display()
            .to_string();
        let write_origin_xattr = cfg.downloads.write_origin_xattr;
        let persisted = self.controller.all_persisted_shield_overrides();

        self.last_synced_color_scheme = Some((initial_dark, initial_bg_rgb));
        let Some(host) = &mut self.host else {
            return;
        };
        host.set_color_scheme(initial_dark, initial_bg_rgb);
        host.configure_downloads(download_dir, write_origin_xattr);
        host.set_default_shield_mode(store_to_wire_shield_mode(config_shield_to_store(
            cfg.shield.mode,
        )));

        // 1. Apply declarative `config.lua` per-site Shield rules first.
        for (site_host, rule) in &cfg.sites {
            if let Some(site_mode) = rule.shield {
                let wire = store_to_wire_shield_mode(config_shield_to_store(site_mode));
                host.set_host_shield_mode(site_host.clone(), wire);
            }
        }
        // 2. Apply SQLite `shield_overrides` (runtime overrides win over config defaults).
        for (site_host, mode, allowed_hosts) in persisted {
            host.set_host_shield_mode(site_host.clone(), mode);
            for allowed in allowed_hosts {
                host.allow_shield_host(allowed, site_host.clone());
            }
        }
    }

    /// Ensure any persisted SQLite or `config.lua` Shield override for `host` has been
    /// pushed to `omasium-cef` BEFORE creating or navigating a view (never on commit,
    /// because `SetHostShieldMode` triggers a reload on already-committed views).
    fn ensure_shield_override_synced_for_host(&mut self, raw_host: &str) {
        let host_key = raw_host.trim().to_ascii_lowercase();
        if host_key.is_empty() {
            return;
        }
        let already_synced = self
            .host
            .as_ref()
            .is_some_and(|h| h.synced_shield_hosts.contains(&host_key));
        if already_synced {
            return;
        }
        let persisted = self.controller.persisted_shield_override(&host_key);
        let config_mode = self
            .config_manager
            .config()
            .sites
            .get(&host_key)
            .and_then(|r| r.shield)
            .map(|m| store_to_wire_shield_mode(config_shield_to_store(m)));

        let Some(host) = &mut self.host else {
            return;
        };
        if let Some(ov) = persisted {
            host.set_host_shield_mode(host_key.clone(), store_to_wire_shield_mode(ov.mode));
            for allowed in ov.allowed_hosts {
                host.allow_shield_host(allowed, host_key.clone());
            }
        } else if let Some(wire) = config_mode {
            host.set_host_shield_mode(host_key, wire);
        }
    }

    pub(super) fn bind_page_input_for_active_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_vid = self
            .devtools_drawer
            .filter(|d| d.focused && self.views.contains_key(&d.devtools_view_id))
            .map(|d| d.devtools_view_id)
            .or_else(|| self.controller.active_view_id())
            .filter(|vid| self.views.contains_key(vid) && self.host.is_some());
        if self.bound_input_view == active_vid {
            return;
        }
        self.page_input.update(cx, |p, _| p.detach_sink());
        self.bound_input_view = active_vid;
        let Some(vid) = active_vid else {
            return;
        };
        let Some(host) = &self.host else {
            return;
        };
        let sender = host.session.sender();
        let vid_raw = vid.raw();
        let (doc, synced) = self
            .views
            .get(&vid)
            .map(|v| (v.surface.document, v.surface.is_geometry_synced()))
            .unwrap_or((0, false));
        self.page_input.update(cx, |p, cx| {
            p.attach_sink(Rc::new(move |cmd| sender.send_view(vid_raw, cmd)));
            if doc > 0 {
                p.on_document_committed(doc, window, cx);
                p.set_ready(synced);
            }
        });
    }

    /// Detach a live `TabSurface` from this window WITHOUT closing its CEF browser,
    /// releasing only this window's GPU/software image handles and unbinding the
    /// view from this window's `HostRouter` endpoint (`Wave C`).
    pub(super) fn detach_view_surface_for_transfer(
        &mut self,
        view_id: ViewId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<DetachedSurfaceSnapshot> {
        if self.bound_input_view == Some(view_id) {
            self.page_input.update(cx, |p, _| p.detach_sink());
            self.bound_input_view = None;
        }
        let favicon = self.favicons_by_view.remove(&view_id);
        let mut view = self.views.remove(&view_id)?;
        let snapshot = DetachedSurfaceSnapshot {
            view_id,
            document: view.surface.document,
            layout_revision: view.surface.layout.revision,
            title: view.title.clone(),
            back: view.back,
            forward: view.forward,
            busy: view.busy,
            zoom_level: view.surface.zoom_level,
            mode: view.mode,
            favicon,
        };
        view.a11y.clear();
        view.clear_popup(window);
        view.clear_surface(self.host.as_ref(), window);
        if let Some(host) = &self.host {
            host.unbind_view(view_id);
        }
        self.remove_reader_state_for_view(view_id);
        self.remove_mpris_for_view(view_id);
        Some(snapshot)
    }

    /// Adopt an already-live CEF view into this window's shared `AppCefHost` and
    /// `HostRouter`, requesting a fresh frame/GPU pool for this window's atlas
    /// without reloading the page (`Wave C`).
    pub(super) fn attach_transferred_view_surface(
        &mut self,
        snap: DetachedSurfaceSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.last_disconnect_error = None;
        self.ensure_host(snap.mode, window, cx)?;
        let (wake_tx, host_unavail) = {
            let host = self.host.as_ref().expect("host ensured");
            (
                host.release_wake_tx.clone(),
                host.accelerated_unavailable.clone(),
            )
        };
        let bounds = self.chrome_layout(window).page_bounds;
        let scale = window.scale_factor();
        let next_rev = snap.layout_revision.saturating_add(1).max(2);
        let layout = PageLayout::new(next_rev, bounds, scale);
        let a11y_enabled = window.is_a11y_active();
        let mut surface = TabSurface::new(
            snap.view_id,
            layout,
            snap.mode,
            false,
            self.surface_registry.as_ref(),
            wake_tx.as_ref(),
            host_unavail,
            cx,
        );
        surface.surface.document = snap.document;
        surface.surface.zoom_level = snap.zoom_level;
        surface.title = snap.title;
        surface.back = snap.back;
        surface.forward = snap.forward;
        surface.busy = snap.busy;
        if let Some(consumer) = &mut surface.gpu_consumer {
            if snap.document > 0 {
                let _ = consumer.set_document(DocumentId(snap.document));
            }
            let _ = consumer.set_geometry(GeometryRevision(layout.revision));
            consumer.set_visible(true);
        }
        let a11y_cmd = surface.a11y.sync_active(a11y_enabled);
        if let Some(favicon) = snap.favicon {
            self.favicons_by_view.insert(snap.view_id, favicon);
        }
        if let Some(host) = &self.host {
            // Rebind router ownership BEFORE requesting resize / GPU pool rebuild
            // so the very next PoolAllocate & FrameReady route straight here.
            host.bind_view(snap.view_id);
            surface.flush_frame_control(Some(host));
            host.session
                .sender()
                .send_view(snap.view_id.raw(), Control::Resize(layout));
            host.session.send(&HostCommand::SetHidden {
                view_id: snap.view_id.raw(),
                hidden: false,
            });
            if snap.mode == RenderMode::Accelerated {
                host.session
                    .send_frame_control(&ConsumerMessage::RequestPoolRebuild {
                        session: SessionId(snap.view_id.raw()),
                        geometry: GeometryRevision(layout.revision),
                        surface: SurfaceKind::MainPage,
                        reason: PoolRebuildReason::GeometryChanged,
                    });
            }
            if let Some(cmd) = a11y_cmd {
                host.session.sender().send_view(snap.view_id.raw(), cmd);
            }
        }
        self.views.insert(snap.view_id, surface);
        self.bind_page_input_for_active_view(window, cx);
        self.sync_window_title(window);
        if !self.editing(window, cx) {
            self.restore_address(window, cx);
        }
        Ok(())
    }

    pub(super) fn apply_engine_effects(
        &mut self,
        effects: Vec<EngineEffect>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial_bounds = self.chrome_layout(window).page_bounds;
        let scale = window.scale_factor();

        for effect in effects {
            match effect {
                EngineEffect::CreateCefView {
                    view_id,
                    route,
                    initially_hidden,
                } => {
                    self.last_disconnect_error = None;
                    let mode = self.effective_render_mode();
                    let layout = PageLayout::new(1, initial_bounds, scale);
                    match self.ensure_host(mode, window, cx) {
                        Ok(()) => {
                            let (wake_tx, host_unavail, target_fps) = {
                                let host = self.host.as_ref().expect("host ensured");
                                (
                                    host.release_wake_tx.clone(),
                                    host.accelerated_unavailable.clone(),
                                    host.target_fps,
                                )
                            };
                            let a11y_enabled = window.is_a11y_active();
                            let mut surface = TabSurface::new(
                                view_id,
                                layout,
                                mode,
                                initially_hidden,
                                self.surface_registry.as_ref(),
                                wake_tx.as_ref(),
                                host_unavail,
                                cx,
                            );
                            let _ = surface.a11y.sync_active(a11y_enabled);
                            let route_host = host_from_url(route.url());
                            self.ensure_shield_override_synced_for_host(&route_host);
                            let is_private = self.controller.view_is_private(view_id);
                            let profile_storage_key =
                                self.controller.view_profile_storage_key(view_id);
                            if let Some(host) = &self.host {
                                host.bind_view(view_id);
                                host.session.send(&HostCommand::CreateView {
                                    view_id: view_id.raw(),
                                    route,
                                    layout,
                                    target_fps,
                                    initially_hidden,
                                    a11y_enabled,
                                    is_private,
                                    profile_storage_key,
                                });
                                if is_private {
                                    host.set_view_privacy(view_id, true);
                                }
                            }
                            self.views.insert(view_id, surface);
                        }
                        Err(error) => {
                            let tab_num = self.controller.tab_number_for_view(view_id);
                            let mut surface = TabSurface::new(
                                view_id,
                                layout,
                                mode,
                                initially_hidden,
                                self.surface_registry.as_ref(),
                                None,
                                None,
                                cx,
                            );
                            surface.fail(tab_num, error, None, window);
                            self.views.insert(view_id, surface);
                        }
                    }
                }
                EngineEffect::NavigateCefView { view_id, route } => {
                    let route_host = host_from_url(route.url());
                    self.ensure_shield_override_synced_for_host(&route_host);
                    self.send_to_view(view_id, Control::Navigate(route));
                }
                EngineEffect::ReloadCefView { view_id } => {
                    if self.host.is_some() {
                        self.send_to_view(view_id, Control::Reload);
                    }
                }
                EngineEffect::StopCefView { view_id } => {
                    if let Some(view) = self.views.get_mut(&view_id) {
                        view.busy = false;
                    }
                    if self.host.is_some() {
                        self.send_to_view(view_id, Control::StopLoad);
                    }
                }
                EngineEffect::BackCefView { view_id } => {
                    self.send_to_view(view_id, Control::Back);
                }
                EngineEffect::ForwardCefView { view_id } => {
                    self.send_to_view(view_id, Control::Forward);
                }
                EngineEffect::SetHidden {
                    view_id,
                    hidden: true,
                } => {
                    // Phase 3 E4: Immediately retire GPUI-side GPU/software images
                    // and instruct `omasium-cef` to call `WasHidden(true)` + drop
                    // the hidden view's Vulkan slot pool immediately.
                    let host_ref = self.host.as_ref();
                    if let Some(view) = self.views.get_mut(&view_id) {
                        view.hidden = true;
                        view.scroll_inertia_task = None;
                        view.kinetic.reset();
                        view.clear_popup(window);
                        let _ = view.pointer.on_overlay_opened();
                        view.clear_surface(host_ref, window);
                        if let Some(consumer) = &mut view.gpu_consumer {
                            consumer.set_visible(false);
                        }
                        view.flush_frame_control(host_ref);
                    }
                    if let Some(host) = &self.host {
                        host.session.send(&HostCommand::SetHidden {
                            view_id: view_id.raw(),
                            hidden: true,
                        });
                    }
                }
                EngineEffect::SetHidden {
                    view_id,
                    hidden: false,
                } => {
                    let current_bounds = self.chrome_layout(window).page_bounds;
                    let resize_cmd;
                    let a11y_cmd;
                    {
                        let host_ref = self.host.as_ref();
                        if let Some(view) = self.views.get_mut(&view_id) {
                            view.hidden = false;
                            resize_cmd = view.surface.measure(current_bounds, scale);
                            if let Some(layout) = resize_cmd
                                && let Some(consumer) = &mut view.gpu_consumer
                                && let Some(old) =
                                    consumer.set_geometry(GeometryRevision(layout.revision))
                            {
                                let _ = window.drop_image(old.image());
                            }
                            if let Some(consumer) = &mut view.gpu_consumer {
                                consumer.set_visible(true);
                            }
                            view.flush_frame_control(host_ref);
                            a11y_cmd = view.a11y.sync_active(window.is_a11y_active());
                        } else {
                            resize_cmd = None;
                            a11y_cmd = None;
                        }
                    }
                    if let Some(layout) = resize_cmd {
                        self.send_to_view(view_id, Control::Resize(layout));
                    }
                    if let Some(cmd) = a11y_cmd {
                        self.send_to_view(view_id, cmd);
                    }
                    if let Some(host) = &self.host {
                        host.session.send(&HostCommand::SetHidden {
                            view_id: view_id.raw(),
                            hidden: false,
                        });
                    }
                }
                EngineEffect::SetFocus { view_id, focused } => {
                    self.send_to_view(view_id, Control::Focus(focused));
                }
                EngineEffect::SetWebLifecycleState { view_id, frozen } => {
                    if let Some(host) = &self.host {
                        host.session.send(&HostCommand::SetWebLifecycleState {
                            view_id: view_id.raw(),
                            frozen,
                        });
                    }
                }
                EngineEffect::RespondBeforeUnload { view_id, allow } => {
                    if let Some(host) = &self.host {
                        host.session.send(&HostCommand::RespondBeforeUnload {
                            view_id: view_id.raw(),
                            allow,
                        });
                    }
                }
                EngineEffect::CloseCefView { view_id, forced } => {
                    if let Some(host) = &self.host {
                        host.session.send(&HostCommand::CloseView {
                            view_id: view_id.raw(),
                            forced,
                        });
                        if forced {
                            host.unbind_view(view_id);
                        }
                    }
                    if forced {
                        if self.bound_input_view == Some(view_id) {
                            self.page_input.update(cx, |p, _| p.detach_sink());
                            self.bound_input_view = None;
                        }
                        if self
                            .pending_before_unload
                            .is_some_and(|(v, _)| v == view_id)
                        {
                            self.pending_before_unload = None;
                        }
                        if let Some(mut view) = self.views.remove(&view_id) {
                            view.a11y.clear();
                            view.clear_popup(window);
                            view.clear_surface(self.host.as_ref(), window);
                        }
                        self.abort_passkey_for_view(view_id, window, cx);
                        self.cdp_bridge.fail_view(view_id.raw(), "view closed");
                        self.remove_mpris_for_view(view_id);
                    }
                }
            }
        }

        self.bind_page_input_for_active_view(window, cx);
        self.sync_window_title(window);
        if !self.editing(window, cx) {
            self.restore_address(window, cx);
        }
    }

    fn on_host_disconnected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.page_input
            .update(cx, |p, cx| p.on_document_invalidated(window, cx));
        self.page_input.update(cx, |p, _| p.detach_sink());
        self.bound_input_view = None;
        self.pending_before_unload = None;
        self.controller.set_live_lifecycle_ack_mode(false);
        self.host.take();
        self.last_disconnect_error = Some("Browser engine disconnected".into());

        self.abort_live_passkey_on_disconnect(window, cx);
        self.cdp_bridge
            .fail_all_pending("CEF helper host disconnected");
        let affected: Vec<ViewId> = self.views.keys().copied().collect();
        self.clear_all_mpris();
        for (vid, mut view) in std::mem::take(&mut self.views) {
            let tab_num = self.controller.tab_number_for_view(vid);
            view.a11y.reset_sync_for_new_session();
            view.fail(tab_num, "Browser engine disconnected".into(), None, window);
        }
        self.controller.on_cef_host_disconnected(affected);

        if !self.editing(window, cx) && self.chrome.overlay.is_none() {
            self.focus.focus(window, cx);
        }
        cx.notify();
    }

    fn reload_all_in_software_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.render_preference = RenderPreference::Software;
        self.abort_live_passkey_on_disconnect(window, cx);
        self.cdp_bridge
            .fail_all_pending("Switching browser engine to Software mode");
        // Snapshot affected view IDs BEFORE `ensure_host` drains `self.views` so a
        // startup failure still marks every affected tab cleanly (`Astra P1 #14`).
        let affected: Vec<ViewId> = self.views.keys().copied().collect();
        if let Err(err) = self.ensure_host(RenderMode::Software, window, cx) {
            self.shutdown_all_views(window, cx);
            self.controller.on_cef_host_disconnected(affected);
            self.last_disconnect_error = Some(err);
        }
        cx.notify();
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
        let Some(vid) = self.controller.active_view_id() else {
            return;
        };
        let needs_focus = matches!(
            action,
            A11yAction::Focus | A11yAction::Activate | A11yAction::SetValue(_)
        );
        let built = {
            let Some(view) = self.views.get_mut(&vid) else {
                return;
            };
            if view.surface.error.is_some() {
                return;
            }
            view.a11y.build_action_request(key, action)
        };
        match built {
            Ok(command) => {
                if needs_focus {
                    self.focus_page(window, cx);
                }
                self.send_to_view(vid, command);
            }
            Err(status) => {
                eprintln!("omasium: rejected local a11y action -> {status:?}");
            }
        }
    }

    fn apply_measured_layout(
        &mut self,
        vid: ViewId,
        measured: PageBounds,
        scale: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(next) = self
            .views
            .get_mut(&vid)
            .and_then(|view| view.surface.measure(measured, scale))
        else {
            return;
        };
        self.suspend_page_interaction(window, cx);
        {
            let host_ref = self.host.as_ref();
            if let Some(view) = self.views.get_mut(&vid)
                && view.mode == RenderMode::Accelerated
            {
                view.release_pending_future_frame(host_ref);
                if view.surface.can_display_retained() {
                    if let Some(current) = view.gpu_token.take() {
                        view.set_retained_gpu_token(Some(current), window);
                    }
                } else {
                    view.clear_surface(host_ref, window);
                }
                self.page_input.update(cx, |p, _| p.set_ready(false));
                let retained_id = view
                    .retained_gpu_token
                    .as_ref()
                    .map(GpuSurfaceToken::image_id);
                if let Some(consumer) = &mut view.gpu_consumer {
                    if let Some(old) = consumer.set_geometry(GeometryRevision(next.revision))
                        && Some(old.image_id()) != retained_id
                    {
                        let _ = window.drop_image(old.image());
                    }
                    view.flush_frame_control(host_ref);
                }
            }
        }
        self.send_to_view(vid, Control::Resize(next));
    }

    pub(super) fn flush_pending_drag_resize(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((exact_bounds, scale)) = self.right_panel.resize_coalescer.finish_drag()
            && let Some(vid) = self.controller.active_view_id()
        {
            self.apply_measured_layout(vid, exact_bounds, scale, window, cx);
        }
    }

    fn measure_view(
        &mut self,
        vid: ViewId,
        measured: PageBounds,
        scale: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaintSnapshot> {
        let effective = self.effective_render_mode();
        if self.host.as_ref().is_some_and(|h| h.mode != effective) {
            let _ = self.ensure_host(effective, window, cx);
        }
        if self.right_panel.resize_drag.is_some() {
            if let Some(quantized) =
                self.right_panel
                    .resize_coalescer
                    .on_drag_measure(measured, scale, Instant::now())
            {
                self.apply_measured_layout(vid, quantized, scale, window, cx);
            }
        } else {
            self.apply_measured_layout(vid, measured, scale, window, cx);
        }
        let view = self.views.get(&vid)?;
        let frame = view.presented_frame()?;
        Some(PaintSnapshot {
            slot: view.surface.layout.snapped,
            frame,
        })
    }

    fn flush_gpu_releases(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active_vid = self.controller.active_view_id();
        let host_ref = self.host.as_ref();
        let mut active_device_lost = false;
        for (&vid, view) in &mut self.views {
            let mut device_lost = false;
            if let Some(consumer) = &mut view.gpu_consumer
                && let Some(old) = consumer.sync_device_generation()
            {
                let _ = window.drop_image(old.image());
                device_lost = true;
            }
            if let Some(popup_consumer) = &mut view.popup_gpu_consumer
                && let Some(old) = popup_consumer.sync_device_generation()
            {
                let _ = window.drop_image(old.image());
                view.set_popup_gpu_token(None, window);
            }
            if device_lost {
                view.gpu_token = None;
                view.set_retained_gpu_token(None, window);
                view.surface.presented = None;
                if active_vid == Some(vid) {
                    active_device_lost = true;
                }
            }
            view.flush_frame_control(host_ref);
        }
        if active_device_lost {
            self.page_input.update(cx, |p, _| p.set_ready(false));
        }
    }

    fn update_gpu_frames(
        &mut self,
        messages: Vec<ProducerMessage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut by_view: BTreeMap<ViewId, (Vec<ProducerMessage>, Vec<ProducerMessage>)> =
            BTreeMap::new();
        let mut changed = false;

        for message in messages {
            let session = producer_message_session(&message);
            if session.0 == 0 {
                if let ProducerMessage::AcceleratedUnavailable {
                    reason,
                    missing_guarantees,
                    ..
                } = message
                {
                    eprintln!("omasium: accelerated surface unavailable · {reason}");
                    if let Some(host) = &mut self.host {
                        host.accelerated_unavailable =
                            Some((reason.clone(), missing_guarantees.clone()));
                    }
                    let host_ref = self.host.as_ref();
                    for view in self.views.values_mut() {
                        view.accelerated_unavailable =
                            Some((reason.clone(), missing_guarantees.clone()));
                        view.clear_surface(host_ref, window);
                    }
                    self.page_input.update(cx, |p, _| p.set_ready(false));
                    changed = true;
                }
                continue;
            }
            let view_id = ViewId::new(session.0);
            if !self.views.contains_key(&view_id) {
                if let ProducerMessage::FrameReady(frame) = message
                    && let Some(host) = &self.host
                {
                    host.session
                        .send_frame_control(&ConsumerMessage::SlotReleased {
                            session: frame.session,
                            pool: frame.pool,
                            slot: frame.slot,
                            sequence: frame.sequence,
                        });
                }
                continue;
            }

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
                by_view.entry(view_id).or_default().1.push(message);
                continue;
            }
            if let ProducerMessage::FrameReady(frame) = message {
                let host_ref = self.host.as_ref();
                if let Some(view) = self.views.get_mut(&view_id) {
                    if frame.document.0 > view.surface.document {
                        view.release_pending_future_frame(host_ref);
                        view.pending_future_frame = Some(frame);
                        continue;
                    }
                    if view.hidden {
                        // Hidden view slot retired per E4; release any late in-flight frame.
                        if let Some(host) = host_ref {
                            host.session
                                .send_frame_control(&ConsumerMessage::SlotReleased {
                                    session: frame.session,
                                    pool: frame.pool,
                                    slot: frame.slot,
                                    sequence: frame.sequence,
                                });
                        }
                        continue;
                    }
                }
                by_view
                    .entry(view_id)
                    .or_default()
                    .0
                    .push(ProducerMessage::FrameReady(frame));
            } else {
                by_view.entry(view_id).or_default().0.push(message);
            }
        }

        for (view_id, (main_batch, popup_batch)) in by_view {
            if !main_batch.is_empty() {
                changed |= self.apply_main_gpu_messages(view_id, main_batch, window, cx);
            }
            if !popup_batch.is_empty() {
                self.apply_popup_gpu_messages(view_id, popup_batch, window, cx);
            }
            let host_ref = self.host.as_ref();
            if let Some(view) = self.views.get_mut(&view_id) {
                view.flush_frame_control(host_ref);
            }
        }

        if changed {
            cx.notify();
        }
    }

    fn apply_main_gpu_messages(
        &mut self,
        view_id: ViewId,
        messages: Vec<ProducerMessage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let is_active = self.controller.active_view_id() == Some(view_id);
        let is_visible = self.controller.is_view_visible(view_id);
        let tab_num = self.controller.tab_number_for_view(view_id);
        let host_ref = self.host.as_ref();
        let Some(view) = self.views.get_mut(&view_id) else {
            return false;
        };
        let Some(consumer) = &mut view.gpu_consumer else {
            return false;
        };
        if let Some(old) = consumer.sync_device_generation() {
            let _ = window.drop_image(old.image());
            view.gpu_token = None;
            if let Some(retained) = view.retained_gpu_token.take() {
                let _ = window.drop_image(retained.image());
            }
            view.surface.presented = None;
            if is_active {
                self.page_input.update(cx, |p, _| p.set_ready(false));
            }
        }
        let mut became_ready = false;
        let mut became_unavailable = false;
        let mut failure = None;
        for message in messages {
            if matches!(message, ProducerMessage::ProducerCongested { .. })
                && !view.surface.is_geometry_synced()
                && let Some(retained) = view.retained_gpu_token.take()
            {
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
        let mut notify_canvas: Option<Entity<WebCanvasView>> = None;
        if let Some((reason, missing)) = failure {
            eprintln!("omasium: accelerated surface unavailable · {reason}");
            view.accelerated_unavailable = Some((reason, missing));
            view.clear_surface(host_ref, window);
            became_unavailable = true;
            changed = true;
        } else if let Some((token, previous)) = consumer.acquire_next_token() {
            let had_frame_before = view.surface.presented.is_some();
            let doc = view.surface.document;
            let rev = view.surface.layout.revision;
            if view.logged_revision != rev {
                view.logged_revision = rev;
                eprintln!(
                    "omasium: tab {tab_num} document {} · first frame {}×{} at {} ms (rev {rev}, scale {}×, GPU, cpu_upload_bytes={})",
                    doc,
                    token.width(),
                    token.height(),
                    view.started.elapsed().as_millis(),
                    view.surface.layout.scale,
                    consumer.gpu_counters().cpu_upload_bytes,
                );
            }
            view.surface
                .accept_gpu_frame(doc, rev, token.width(), token.height());
            view.gpu_token = Some(token);
            view.set_retained_gpu_token(None, window);
            became_ready = true;
            if is_visible {
                if had_frame_before {
                    notify_canvas = Some(view.canvas_view.clone());
                } else {
                    // First frame transitions off the loading placeholder in `Shell`.
                    changed = true;
                }
            }
            if let Some(old) = previous {
                let _ = window.drop_image(old.image());
            }
        }
        if let Some(canvas_view) = notify_canvas {
            canvas_view.update(cx, |_, cx| cx.notify());
        }
        if is_active {
            if became_ready {
                self.page_input.update(cx, |p, _| p.set_ready(true));
            } else if became_unavailable {
                self.page_input.update(cx, |p, _| p.set_ready(false));
            }
        }
        changed
    }

    fn apply_popup_gpu_messages(
        &mut self,
        view_id: ViewId,
        messages: Vec<ProducerMessage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_visible = self.controller.is_view_visible(view_id);
        let Some(view) = self.views.get_mut(&view_id) else {
            return;
        };
        let Some(consumer) = &mut view.popup_gpu_consumer else {
            return;
        };
        if let Some(old) = consumer.sync_device_generation() {
            let _ = window.drop_image(old.image());
            if let Some(popup_old) = view.popup_gpu_token.take() {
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
            view.popup_gpu_token = Some(token);
            if let Some(old) = previous {
                let _ = window.drop_image(old.image());
            }
            if is_visible {
                let canvas_view = view.canvas_view.clone();
                canvas_view.update(cx, |_, cx| cx.notify());
            }
        }
    }

    fn update_host_batch(
        &mut self,
        batch: Vec<engine::HostMessage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Coalesce queued software `Update::Paint` frames per view so stale frames in a burst
        // are dropped without allocating or uploading redundant multi-megabyte `RenderImage`s.
        let mut last_paint_idx: BTreeMap<u64, usize> = BTreeMap::new();
        for (idx, msg) in batch.iter().enumerate() {
            if let HelperPacket::Core(HelperMessage::ViewEvent { view_id, event }) = &msg.packet
                && matches!(event.kind, Update::Paint { .. })
            {
                last_paint_idx.insert(*view_id, idx);
            }
        }
        let mut notify = false;
        for (idx, message) in batch.into_iter().enumerate() {
            if let HelperPacket::Core(HelperMessage::ViewEvent { view_id, event }) = &message.packet
                && matches!(event.kind, Update::Paint { .. })
                && last_paint_idx.get(view_id) != Some(&idx)
            {
                continue;
            }
            notify |= self.update_host_message(message, window, cx);
        }
        if notify {
            cx.notify();
        }
    }

    fn update_host_message(
        &mut self,
        host_msg: engine::HostMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let core_message = match host_msg.packet {
            HelperPacket::Core(msg) => msg,
            HelperPacket::Extended(ext) => {
                return self.handle_helper_extension_event(ext, window, cx);
            }
        };
        let (view_id, event, pixels) = match core_message {
            HelperMessage::ViewCreated { .. } => return false,
            HelperMessage::ViewClosed { view_id } => {
                let vid = ViewId::new(view_id);
                if let Some(host) = &self.host {
                    host.unbind_view(vid);
                }
                if self.bound_input_view == Some(vid) {
                    self.page_input.update(cx, |p, _| p.detach_sink());
                    self.bound_input_view = None;
                }
                if self.pending_before_unload.is_some_and(|(v, _)| v == vid) {
                    self.pending_before_unload = None;
                }
                self.abort_passkey_for_view(vid, window, cx);
                self.cdp_bridge.fail_view(vid.raw(), "view closed");
                self.remove_reader_state_for_view(vid);
                self.remove_mpris_for_view(vid);
                self.favicons_by_view.remove(&vid);
                if let Some(mut view) = self.views.remove(&vid) {
                    view.a11y.clear();
                    view.clear_popup(window);
                    view.clear_surface(self.host.as_ref(), window);
                }
                let fx = self.controller.on_cef_view_closed_ack(vid);
                if !fx.is_empty() {
                    self.apply_engine_effects(fx, window, cx);
                }
                return true;
            }
            HelperMessage::ViewCreateFailed { view_id, reason } => {
                let vid = ViewId::new(view_id);
                let tab_num = self.controller.tab_number_for_view(vid);
                let host_ref = self.host.as_ref();
                if let Some(view) = self.views.get_mut(&vid) {
                    view.fail(tab_num, reason, host_ref, window);
                }
                return true;
            }
            HelperMessage::ViewEvent { view_id, event } => {
                (ViewId::new(view_id), event, host_msg.pixels)
            }
        };

        if !self.views.contains_key(&view_id) {
            return false;
        }
        let is_devtools = self
            .devtools_drawer
            .is_some_and(|d| d.devtools_view_id == view_id);
        let is_active = if is_devtools {
            self.devtools_drawer.is_some_and(|d| d.focused)
        } else {
            self.controller.active_view_id() == Some(view_id)
                && !self.devtools_drawer.is_some_and(|d| d.focused)
        };
        let is_visible = self.controller.is_view_visible(view_id) || is_devtools;
        let tab_num = self.controller.tab_number_for_view(view_id);

        if event.document < self.views[&view_id].surface.document {
            return false;
        }

        match event.kind {
            Update::Committed(route) => {
                let deferred_frame = {
                    let host_ref = self.host.as_ref();
                    let view = self.views.get_mut(&view_id).expect("checked present");
                    view.surface.commit(event.document);
                    view.logged_revision = 0;
                    view.logged_fallback_revision = 0;
                    view.title.clear();
                    view.cursor = CursorKind::Default;
                    view.pointer.reset_document();
                    view.kinetic.reset();
                    view.scroll_inertia_task = None;
                    view.pinch_scale = 1.0;
                    view.clear_popup(window);
                    view.set_image(None, window);
                    view.set_gpu_token(None, window);
                    view.set_retained_gpu_token(None, window);
                    if let Some(consumer) = &mut view.gpu_consumer
                        && let Some(old) = consumer.set_document(DocumentId(event.document))
                    {
                        let _ = window.drop_image(old.image());
                    }
                    if let Some(popup_consumer) = &mut view.popup_gpu_consumer
                        && let Some(old) = popup_consumer.set_document(DocumentId(event.document))
                    {
                        let _ = window.drop_image(old.image());
                    }
                    view.flush_frame_control(host_ref);
                    let deferred = match view.pending_future_frame.as_ref() {
                        Some(frame) if frame.document.0 == event.document => {
                            view.pending_future_frame.take()
                        }
                        Some(frame) if frame.document.0 < event.document => {
                            view.release_pending_future_frame(host_ref);
                            None
                        }
                        _ => None,
                    };
                    view.a11y.on_committed(event.document);
                    deferred
                };

                if is_devtools {
                    if self.bound_input_view == Some(view_id) {
                        self.page_input.update(cx, |p, cx| {
                            p.on_document_committed(event.document, window, cx)
                        });
                    }
                    if let Some(frame) = deferred_frame {
                        self.update_gpu_frames(
                            vec![ProducerMessage::FrameReady(frame)],
                            window,
                            cx,
                        );
                    }
                    return true;
                }

                let prev_host = self
                    .controller
                    .tab_by_view(view_id)
                    .map(|t| host_from_url(&t.current_url))
                    .unwrap_or_default();
                let next_host = host_from_url(route.url());
                if prev_host != next_host {
                    self.favicons_by_view.remove(&view_id);
                }
                self.invalidate_reader_snapshot_for_view(view_id);
                self.controller
                    .on_cef_committed(view_id, event.document, &route);
                self.controller.save_session_snapshot();
                self.on_reader_nav_committed(view_id, event.document, route.url(), window, cx);
                // Reapply persisted per-host zoom level (or reset to 100% on host change).
                let target_zoom = self
                    .controller
                    .saved_zoom_for_view_url(view_id, route.url())
                    .unwrap_or(0.0);
                if let Some(view) = self.views.get_mut(&view_id)
                    && (view.surface.zoom_level - target_zoom).abs() > 0.001
                {
                    view.surface.zoom_level = target_zoom;
                    self.send_to_view(view_id, Control::SetZoom(target_zoom));
                }
                eprintln!(
                    "omasium: tab {tab_num} document {} · committed {}",
                    event.document,
                    route.url()
                );

                if is_active {
                    window.set_window_title("omasium");
                    self.page_input.update(cx, |p, cx| {
                        p.on_document_committed(event.document, window, cx)
                    });
                    if self.chrome.overlay.is_none() && !self.editing(window, cx) {
                        self.restore_address(window, cx);
                        if !self.is_right_panel_text_focused(window, cx) {
                            self.focus_page(window, cx);
                        }
                    }
                    self.sync_note_editor_for_active_tab(window, cx);
                }
                if let Some(frame) = deferred_frame {
                    self.update_gpu_frames(vec![ProducerMessage::FrameReady(frame)], window, cx);
                }
            }
            Update::Address(route) => {
                {
                    let view = &self.views[&view_id];
                    if event.document != view.surface.document || view.surface.error.is_some() {
                        return false;
                    }
                }
                if is_devtools {
                    return false;
                }
                let prev_url = self
                    .controller
                    .tab_by_view(view_id)
                    .map(|t| t.current_url.clone())
                    .unwrap_or_default();
                if super::shell::reader_view::strip_url_fragment(&prev_url)
                    != super::shell::reader_view::strip_url_fragment(route.url())
                {
                    self.invalidate_reader_snapshot_for_view(view_id);
                }
                self.controller
                    .on_cef_address(view_id, event.document, &route);
                if is_active && !self.editing(window, cx) {
                    self.restore_address(window, cx);
                }
            }
            Update::Failed(reason) => {
                self.invalidate_reader_snapshot_for_view(view_id);
                self.on_reader_nav_failed(view_id, window, cx);
                let host_ref = self.host.as_ref();
                if let Some(view) = self.views.get_mut(&view_id) {
                    view.fail(tab_num, reason, host_ref, window);
                }
                if is_active {
                    self.page_input
                        .update(cx, |p, cx| p.on_document_invalidated(window, cx));
                    if !self.editing(window, cx) && self.chrome.overlay.is_none() {
                        self.focus.focus(window, cx);
                    }
                }
            }
            Update::RendererExited(code) => {
                self.cdp_bridge
                    .fail_view(view_id.raw(), &format!("renderer exited ({code})"));
                self.invalidate_reader_snapshot_for_view(view_id);
                self.on_reader_nav_failed(view_id, window, cx);
                let host_ref = self.host.as_ref();
                if let Some(view) = self.views.get_mut(&view_id) {
                    view.fail(
                        tab_num,
                        format!("Page renderer exited ({code})"),
                        host_ref,
                        window,
                    );
                }
                self.controller.on_cef_renderer_exited(view_id);
                if is_active {
                    self.page_input
                        .update(cx, |p, cx| p.on_document_invalidated(window, cx));
                    if !self.editing(window, cx) && self.chrome.overlay.is_none() {
                        self.focus.focus(window, cx);
                    }
                }
            }
            Update::Loading {
                busy,
                back,
                forward,
            } => {
                if let Some(view) = self.views.get_mut(&view_id) {
                    view.busy = busy;
                    view.back = back;
                    view.forward = forward;
                }
                if is_devtools {
                    return false;
                }
                self.controller
                    .on_cef_loading_state(view_id, busy, back, forward);
                if !busy {
                    self.on_reader_nav_load_finished(view_id, window, cx);
                }
            }
            Update::Title(title) => {
                {
                    let view = self.views.get_mut(&view_id).expect("checked present");
                    if event.document != view.surface.document || view.surface.error.is_some() {
                        return false;
                    }
                    view.title = title.clone();
                }
                if is_devtools {
                    return false;
                }
                self.controller
                    .on_cef_title(view_id, event.document, &title);
                if self.controller.view_audio_state(view_id).audible {
                    self.sync_mpris_for_view(view_id);
                }
                if is_active {
                    window.set_window_title(&format!("{title} — omasium"));
                }
            }
            Update::Cursor(cursor) => {
                let view = self.views.get_mut(&view_id).expect("checked present");
                if event.document != view.surface.document || view.surface.error.is_some() {
                    return false;
                }
                if view.cursor == cursor {
                    return false;
                }
                view.cursor = cursor;
                if is_visible {
                    let canvas_view = view.canvas_view.clone();
                    canvas_view.update(cx, |_, cx| cx.notify());
                }
                return false;
            }
            Update::Fullscreen(fullscreen) => {
                if !is_active {
                    return false;
                }
                let view = self.views.get_mut(&view_id).expect("checked present");
                if event.document != view.surface.document || view.surface.error.is_some() {
                    return false;
                }
                if self.chrome.fullscreen != fullscreen {
                    self.chrome.fullscreen = fullscreen;
                    self.chrome.fullscreen_bar_revealed = false;
                    view.clear_popup(window);
                    if window.is_fullscreen() != fullscreen {
                        window.toggle_fullscreen();
                    }
                }
            }
            Update::PopupShow { popup_id, visible } => {
                if !is_active {
                    if visible {
                        self.send_to_view(view_id, Control::DismissPopup);
                    }
                    return false;
                }
                let page_focused = self.page_input.read(cx).focus_handle().is_focused(window);
                let host_ref = self.host.as_ref();
                let mut should_dismiss = false;
                let mut changed_popup = false;
                {
                    let view = self.views.get_mut(&view_id).expect("checked present");
                    if event.document != view.surface.document || view.surface.error.is_some() {
                        return false;
                    }
                    if visible
                        && (self.chrome.overlay.is_some()
                            || !view.surface.is_geometry_synced()
                            || !page_focused)
                    {
                        view.popup.on_show(popup_id, false);
                        view.set_popup_image(None, window);
                        view.set_popup_gpu_token(None, window);
                        should_dismiss = true;
                    } else if view.popup.on_show(popup_id, visible) {
                        view.set_popup_image(None, window);
                        if !visible {
                            view.set_popup_gpu_token(None, window);
                        }
                        if let Some(popup_consumer) = &mut view.popup_gpu_consumer {
                            if visible
                                && let Some(old) =
                                    popup_consumer.set_geometry(GeometryRevision(popup_id))
                            {
                                let _ = window.drop_image(old.image());
                            }
                            view.flush_frame_control(host_ref);
                        }
                        changed_popup = true;
                    }
                }
                if should_dismiss {
                    self.send_to_view(view_id, Control::DismissPopup);
                    return false;
                }
                if changed_popup {
                    self.page_input.update(cx, |p, cx| {
                        p.set_popup_open(visible, cx);
                        if visible {
                            p.focus_popup(true, window, cx);
                        }
                    });
                }
            }
            Update::PopupRect { popup_id, rect } => {
                let view = self.views.get_mut(&view_id).expect("checked present");
                if event.document != view.surface.document || view.surface.error.is_some() {
                    return false;
                }
                let previous = view.popup.cef_rect();
                if !view.popup.on_rect(popup_id, rect) {
                    return false;
                }
                if previous.is_some() && previous != Some(rect) {
                    view.set_popup_image(None, window);
                    view.set_popup_gpu_token(None, window);
                }
                return is_active;
            }
            Update::PopupPaint {
                popup_id,
                rect,
                width,
                height,
            } => {
                let view = self.views.get_mut(&view_id).expect("checked present");
                if event.document != view.surface.document || view.surface.error.is_some() {
                    return false;
                }
                if !view.popup.accepts_paint(popup_id, rect) {
                    return false;
                }
                let Some(image) = image::RgbaImage::from_raw(width, height, pixels) else {
                    return false;
                };
                view.set_popup_image(
                    Some(Arc::new(RenderImage::new([image::Frame::new(image)]))),
                    window,
                );
                if is_visible {
                    let canvas_view = view.canvas_view.clone();
                    canvas_view.update(cx, |_, cx| cx.notify());
                }
                return false;
            }
            Update::Paint {
                layout_revision,
                scale,
                scale_mode,
                width,
                height,
                ..
            } => {
                let view = self.views.get_mut(&view_id).expect("checked present");
                if view.mode != RenderMode::Software || view.hidden {
                    return false;
                }
                let had_frame_before = view.surface.presented.is_some();
                let meta = FrameMeta {
                    document: event.document,
                    layout_revision,
                    scale,
                    scale_mode,
                    width,
                    height,
                };
                if !view.surface.accept_paint(event.document, meta, &pixels) {
                    return false;
                }
                let Some(image) = image::RgbaImage::from_raw(width, height, pixels) else {
                    return false;
                };
                if view.logged_revision != layout_revision {
                    view.logged_revision = layout_revision;
                    eprintln!(
                        "omasium: tab {tab_num} document {} · first frame {width}×{height} at {} ms (rev {layout_revision}, scale {scale}×)",
                        view.surface.document,
                        view.started.elapsed().as_millis()
                    );
                }
                if scale_mode == ScaleMode::FallbackLogical
                    && view.logged_fallback_revision != layout_revision
                {
                    view.logged_fallback_revision = layout_revision;
                    eprintln!(
                        "omasium: tab {tab_num} document {} · scale fallback rev {layout_revision} (requested {scale}× {}×{}, received {width}×{height})",
                        view.surface.document,
                        view.surface.layout.expected_width,
                        view.surface.layout.expected_height
                    );
                }
                view.set_image(
                    Some(Arc::new(RenderImage::new([image::Frame::new(image)]))),
                    window,
                );
                let canvas_view = view.canvas_view.clone();
                if is_active {
                    self.page_input.update(cx, |p, _| p.set_ready(true));
                }
                if is_visible {
                    if had_frame_before {
                        canvas_view.update(cx, |_, cx| cx.notify());
                        return false;
                    }
                    return true;
                }
                return false;
            }
            Update::Selection(snapshot) => {
                if is_active {
                    self.page_input.update(cx, |p, cx| {
                        p.on_selection_changed(event.document, snapshot, window, cx)
                    });
                }
                return false;
            }
            Update::CompositionRange(snapshot) => {
                if is_active {
                    self.page_input.update(cx, |p, cx| {
                        p.on_composition_range_changed(event.document, snapshot, window, cx)
                    });
                }
                return false;
            }
            Update::TextInputState(mode) => {
                if is_active {
                    self.page_input.update(cx, |p, cx| {
                        p.on_text_input_mode_changed(event.document, mode, window, cx)
                    });
                }
                return false;
            }
            Update::ClipboardText(text) => {
                if is_active {
                    self.page_input
                        .update(cx, |p, cx| p.on_clipboard_text(event.document, text, cx));
                }
                return false;
            }
            Update::A11yTree(delta) => {
                let view = self.views.get_mut(&view_id).expect("checked present");
                if !view.a11y.on_tree_delta(event.document, delta) {
                    return false;
                }
                return is_active;
            }
            Update::A11yLocations(changes) => {
                let view = self.views.get_mut(&view_id).expect("checked present");
                if !view.a11y.on_locations(event.document, &changes) {
                    return false;
                }
                return is_active;
            }
            Update::A11yActionResult(outcome) => {
                let view = self.views.get_mut(&view_id).expect("checked present");
                view.a11y.on_action_outcome(outcome);
                return is_active;
            }
        }
        true
    }

    fn handle_helper_extension_event(
        &mut self,
        event: HelperExtensionEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match event {
            HelperExtensionEvent::FaviconUpdated {
                view_id,
                page_url,
                mime_type,
                bytes,
            } => self.store_favicon(ViewId::new(view_id), &page_url, &mime_type, &bytes),
            HelperExtensionEvent::WebAuthnRequest {
                request_id,
                view_id,
                frame_url,
                cross_origin,
                permissions_policy_allowed,
                request_json,
            } => {
                self.handle_webauthn_request(
                    ViewId::new(view_id),
                    request_id,
                    frame_url,
                    cross_origin,
                    permissions_policy_allowed,
                    request_json,
                    window,
                    cx,
                );
                true
            }
            HelperExtensionEvent::WebAuthnAborted {
                request_id,
                view_id,
            } => {
                self.handle_webauthn_aborted(ViewId::new(view_id), &request_id, window, cx);
                true
            }
            HelperExtensionEvent::ContextMenuRequested(request) => {
                let vid = ViewId::new(request.view_id);
                if self.controller.active_view_id() == Some(vid) {
                    let snapped = self
                        .views
                        .get(&vid)
                        .map(|v| v.geometry().snapped)
                        .unwrap_or_else(|| self.chrome_layout(window).page_bounds);
                    let anchor_x = snapped.x + request.x as f32;
                    let anchor_y = snapped.y + request.y as f32;
                    self.open_web_context_menu(request, anchor_x, anchor_y, window, cx);
                    true
                } else {
                    false
                }
            }
            HelperExtensionEvent::DomSnapshotReady {
                view_id,
                request_id,
                url,
                title,
                html,
                selection_html,
                truncated,
                error,
            } => {
                self.handle_dom_snapshot_ready(
                    ViewId::new(view_id),
                    request_id,
                    url,
                    title,
                    html,
                    selection_html,
                    truncated,
                    error,
                    window,
                    cx,
                );
                true
            }
            HelperExtensionEvent::ReaderImageReady {
                view_id,
                request_id,
                url,
                mime_type,
                data_b64,
                width,
                height,
                error,
            } => self.handle_reader_image_ready(
                ViewId::new(view_id),
                request_id,
                url,
                mime_type,
                data_b64,
                width,
                height,
                error,
            ),
            HelperExtensionEvent::DevToolsStateChanged {
                target_view_id,
                devtools_view_id,
                open,
            } => {
                self.handle_devtools_state_changed(
                    ViewId::new(target_view_id),
                    ViewId::new(devtools_view_id),
                    open,
                    window,
                    cx,
                );
                true
            }
            HelperExtensionEvent::FindResultUpdated {
                view_id,
                count,
                active_match_ordinal,
                ..
            } => {
                if self.controller.active_view_id() == Some(ViewId::new(view_id))
                    && self.find_bar.open
                {
                    self.find_bar.total_matches = count.max(0) as usize;
                    self.find_bar.active_match = active_match_ordinal.max(0) as usize;
                    self.find_bar.has_result = true;
                    return true;
                }
                false
            }
            HelperExtensionEvent::PdfPrintFinished { path, ok, .. } => {
                if ok {
                    let fname = std::path::Path::new(&path)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&path);
                    self.show_toast(format!("Saved PDF: {fname}"), window, cx);
                } else {
                    self.show_toast("Failed to export PDF", window, cx);
                }
                true
            }
            HelperExtensionEvent::PermissionRequested {
                prompt_id,
                view_id,
                origin,
                permissions,
                is_media,
                raw_mask,
            } => {
                self.handle_site_permission_requested(
                    prompt_id,
                    ViewId::new(view_id),
                    origin,
                    permissions,
                    is_media,
                    raw_mask,
                    window,
                    cx,
                );
                true
            }
            HelperExtensionEvent::PermissionPromptDismissed { prompt_id, .. } => {
                let before = self.pending_permissions.len();
                self.pending_permissions
                    .retain(|p| p.prompt_id != prompt_id);
                self.pending_permissions.len() != before
            }
            HelperExtensionEvent::CdpResponse {
                view_id,
                request_id,
                ok,
                result,
                error,
            } => {
                self.cdp_bridge.complete(
                    request_id,
                    super::shell::automation_bridge::CdpCallReply {
                        view_id,
                        ok,
                        result,
                        error,
                    },
                );
                false
            }
            HelperExtensionEvent::WebLifecycleStateApplied {
                view_id,
                frozen,
                ok,
            } => {
                let fx = self.controller.on_web_lifecycle_state_applied(
                    ViewId::new(view_id),
                    frozen,
                    ok,
                );
                if !fx.is_empty() {
                    self.apply_engine_effects(fx, window, cx);
                }
                true
            }
            HelperExtensionEvent::BeforeUnloadRequested { view_id, is_reload } => {
                let vid = ViewId::new(view_id);
                if self.controller.on_before_unload_requested(vid, is_reload) {
                    let fx = self.controller.respond_before_unload(vid, false);
                    self.apply_engine_effects(fx, window, cx);
                } else {
                    self.pending_before_unload = Some((vid, is_reload));
                }
                true
            }
            HelperExtensionEvent::BeforeUnloadCancelled { view_id } => {
                let vid = ViewId::new(view_id);
                if self.pending_before_unload.is_some_and(|(v, _)| v == vid) {
                    self.pending_before_unload = None;
                }
                let fx = self.controller.on_before_unload_cancelled(vid);
                if !fx.is_empty() {
                    self.apply_engine_effects(fx, window, cx);
                }
                true
            }
            other => {
                let event = other;
                let mut toast_msg: Option<String> = None;
                let mut schedule_pill_linger = false;
                let mut sync_mpris_view: Option<ViewId> = None;

                match &event {
                    HelperExtensionEvent::ShieldCustomRuleApplied { host, selector, .. } => {
                        toast_msg = Some(format!("Zapped `{selector}` on {host}"));
                    }
                    HelperExtensionEvent::DownloadCompleted { .. } => {
                        schedule_pill_linger = true;
                    }
                    HelperExtensionEvent::AudioStateChanged { view_id, .. } => {
                        sync_mpris_view = Some(ViewId::new(*view_id));
                    }
                    _ => {}
                }

                self.controller.on_helper_extension_event(event);

                if let Some(vid) = sync_mpris_view {
                    self.sync_mpris_for_view(vid);
                }
                if schedule_pill_linger {
                    self.schedule_download_pill_expiry(window, cx);
                }
                if let Some(msg) = toast_msg {
                    self.show_toast(msg, window, cx);
                }
                true
            }
        }
    }

    pub(super) fn send_to_view(&self, view_id: ViewId, command: Control) {
        if let Some(host) = &self.host {
            host.session.sender().send_view(view_id.raw(), command);
        }
    }

    pub(super) fn send_active(&self, command: Control) {
        if let Some(vid) = self.controller.active_view_id()
            && self.views.contains_key(&vid)
        {
            self.send_to_view(vid, command);
        }
    }

    pub(super) fn cancel_page_capture(&mut self) {
        let cancel = self
            .active_view_mut()
            .and_then(|view| view.pointer.cancel_capture());
        if let Some(out) = cancel {
            self.dispatch_pointer_out(out);
        }
    }

    pub(super) fn suspend_page_interaction(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_scroll_inertia();
        let events = self
            .active_view_mut()
            .map(|view| {
                view.clear_popup(window);
                view.pointer.on_overlay_opened()
            })
            .unwrap_or_default();
        for out in events {
            self.dispatch_pointer_out(out);
        }
        self.page_input
            .update(cx, |p, cx| p.set_popup_open(false, cx));
        self.send_active(Control::DismissPopup);
    }

    pub(super) fn zoom(&mut self, delta: Option<f64>) {
        let Some(vid) = self.controller.active_view_id() else {
            return;
        };
        let level = {
            let Some(view) = self.views.get_mut(&vid) else {
                return;
            };
            view.surface.zoom_level = match delta {
                Some(step) => (view.surface.zoom_level + step).clamp(-8.0, 9.0),
                None => 0.0,
            };
            view.surface.zoom_level
        };
        if let Some(url) = self.controller.active_tab().map(|t| t.current_url.clone()) {
            self.controller.save_zoom_for_view(vid, &url, level);
        }
        self.send_to_view(vid, Control::SetZoom(level));
    }

    pub(super) fn zoom_and_persist(&mut self, delta: Option<f64>, cx: &mut Context<Self>) {
        self.zoom(delta);
        cx.notify();
    }

    pub(super) fn active_zoom_percent(&self) -> u32 {
        let level = self
            .controller
            .active_view_id()
            .and_then(|vid| self.views.get(&vid))
            .map_or(0.0, |v| v.surface.zoom_level);
        (omasium::zoom_factor_for_level(level) * 100.0)
            .round()
            .clamp(25.0, 500.0) as u32
    }

    #[allow(dead_code)]
    pub(super) fn spawn_devtools_surface_if_needed(
        &mut self,
        devtools_vid: ViewId,
        layout: PageLayout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u32 {
        let mode = self.effective_render_mode();
        let _ = self.ensure_host(mode, window, cx);
        let (wake_tx, host_unavail, target_fps) = match &self.host {
            Some(host) => (
                host.release_wake_tx.clone(),
                host.accelerated_unavailable.clone(),
                host.target_fps,
            ),
            None => (None, None, omasium::DEFAULT_FRAME_RATE),
        };
        let surface_registry = self.surface_registry.clone();
        self.views.entry(devtools_vid).or_insert_with(|| {
            TabSurface::new(
                devtools_vid,
                layout,
                mode,
                false,
                surface_registry.as_ref(),
                wake_tx.as_ref(),
                host_unavail,
                cx,
            )
        });
        target_fps
    }

    pub(super) fn teardown_devtools_surface(
        &mut self,
        devtools_vid: ViewId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.bound_input_view == Some(devtools_vid) {
            self.page_input.update(cx, |p, _| p.detach_sink());
            self.bound_input_view = None;
        }
        if let Some(mut view) = self.views.remove(&devtools_vid) {
            view.a11y.clear();
            view.clear_popup(window);
            view.clear_surface(self.host.as_ref(), window);
        }
        self.bind_page_input_for_active_view(window, cx);
    }

    fn dispatch_pointer_out_for_view(&self, vid: ViewId, out: PointerEventOut) {
        match out {
            PointerEventOut::Input {
                x,
                y,
                modifiers,
                action,
            } => {
                if let Some(view) = self.views.get(&vid)
                    && view.surface.is_geometry_synced()
                {
                    self.send_to_view(
                        vid,
                        Control::Input {
                            document: view.surface.document,
                            layout_revision: view.surface.layout.revision,
                            input: Input::Pointer {
                                x,
                                y,
                                modifiers,
                                action,
                            },
                        },
                    );
                }
            }
            PointerEventOut::CancelCapture => self.send_to_view(vid, Control::CancelCapture),
        }
    }

    fn dispatch_pointer_out(&self, out: PointerEventOut) {
        if let Some(vid) = self.controller.active_view_id() {
            self.dispatch_pointer_out_for_view(vid, out);
        }
    }

    pub(super) fn tab(&mut self, reverse: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(kind) = self.chrome.overlay {
            if kind == OverlayKind::Palette {
                self.step_palette_selection(reverse, cx);
            } else if kind == OverlayKind::Archive {
                self.step_archive_scope(reverse, cx);
            } else if kind == OverlayKind::Settings {
                let next = self.chrome.settings_section.step(reverse);
                self.select_settings_section(next, cx);
            }
            return;
        }
        if self.editing(window, cx) {
            self.focus_page(window, cx);
        } else if self.is_right_panel_text_focused(window, cx) {
            // Keep Tab inside chrome editors / Agent PTY without leaking to CEF.
        } else if self.active_view().is_some() && !self.is_active_tab_in_reader() {
            self.page_input
                .update(cx, |p, _| p.handle_tab(reverse, window));
        }
    }

    fn routing_context_for_view(&self, vid: ViewId) -> Option<RoutingContext> {
        let view = self.views.get(&vid)?;
        if !view.surface.is_geometry_synced() {
            return None;
        }
        let geometry = view.geometry();
        let popup = view.popup.placement(&geometry);
        Some(RoutingContext {
            overlay_open: self.chrome.overlay.is_some(),
            geometry,
            popup,
        })
    }

    fn handle_mouse_down_for_view(
        &mut self,
        vid: ViewId,
        tab_id: Option<omasium_core::TabId>,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_devtools = tab_id.is_none();
        if is_devtools {
            if let Some(dt) = &mut self.devtools_drawer
                && dt.devtools_view_id == vid
            {
                dt.focused = true;
                self.bind_page_input_for_active_view(window, cx);
            }
        } else {
            if let Some(tid) = tab_id {
                self.focus_tab_pane_if_split(tid, window, cx);
            }
            // If Chromium Inspect Element picker is active on this page, a left click
            // inspects the clicked DOM element directly instead of clicking links!
            if event.button == gpui::MouseButton::Left
                && let Some(dt) = self.devtools_drawer
                && dt.inspect_picker_active
                && dt.target_view_id == vid
                && let Some(routing) = self.routing_context_for_view(vid)
            {
                let local_x = (f32::from(event.position.x) - routing.geometry.snapped.x)
                    .round()
                    .max(0.0) as i32;
                let local_y = (f32::from(event.position.y) - routing.geometry.snapped.y)
                    .round()
                    .max(0.0) as i32;
                if let Some(drawer) = &mut self.devtools_drawer {
                    drawer.inspect_picker_active = false;
                    drawer.focused = true;
                }
                if let Some(host) = &self.host {
                    host.session.send(&HostCommand::SetInspectPicker {
                        target_view_id: vid.raw(),
                        active: false,
                    });
                    host.session.send(&HostCommand::InspectElementAt {
                        target_view_id: vid.raw(),
                        x: local_x,
                        y: local_y,
                    });
                }
                self.bind_page_input_for_active_view(window, cx);
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if let Some(dt) = &mut self.devtools_drawer
                && dt.focused
            {
                dt.focused = false;
                self.bind_page_input_for_active_view(window, cx);
            }
        }
        self.cancel_scroll_inertia_for_view(vid);
        let Some(routing) = self.routing_context_for_view(vid) else {
            return;
        };
        let out = {
            let Some(view) = self.views.get_mut(&vid) else {
                return;
            };
            let (_, out) = view.pointer.on_mouse_down(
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
            self.focus_region = FocusRegion::Page;
            if routing.popup.is_some() {
                self.page_input
                    .update(cx, |p, cx| p.focus_popup(true, window, cx));
            } else {
                self.focus_page(window, cx);
            }
            self.dispatch_pointer_out_for_view(vid, out);
            cx.notify();
        }
    }

    fn handle_window_mouse_move_for_view(
        &mut self,
        vid: ViewId,
        event: &MouseMoveEvent,
        hovered: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some((start_x, start_width)) = self.right_panel.resize_drag {
            let delta = start_x - f32::from(event.position.x);
            self.right_panel.set_width(start_width + delta);
            cx.notify();
            return;
        }
        if self.update_split_divider_drag(event.position, cx)
            || self.update_devtools_divider_drag(event.position, cx)
        {
            return;
        }
        let Some(routing) = self.routing_context_for_view(vid) else {
            return;
        };
        let outputs = {
            let Some(view) = self.views.get_mut(&vid) else {
                return;
            };
            let pressed = event.pressed_button.map(pointer_button);
            if !view.pointer.is_captured() && !hovered {
                if view.pointer.is_hovered() {
                    view.pointer.on_mouse_move(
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
                view.pointer.on_mouse_move(
                    f32::from(event.position.x),
                    f32::from(event.position.y),
                    pressed,
                    flags(event.modifiers),
                    routing,
                )
            }
        };
        for out in outputs {
            self.dispatch_pointer_out_for_view(vid, out);
        }
    }

    fn handle_window_mouse_up_for_view(
        &mut self,
        vid: ViewId,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.finish_right_panel_resize(window, cx)
            || self.finish_split_divider_drag(window, cx)
            || self.finish_devtools_divider_drag(cx)
        {
            return true;
        }
        let Some(routing) = self.routing_context_for_view(vid) else {
            return false;
        };
        let (was_captured, out) = {
            let Some(view) = self.views.get_mut(&vid) else {
                return false;
            };
            let was_captured = view.pointer.is_captured();
            let out = view.pointer.on_mouse_up(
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
            self.dispatch_pointer_out_for_view(vid, out);
            cx.notify();
        }
        was_captured
    }

    fn handle_window_mouse_exit_for_view(
        &mut self,
        vid: ViewId,
        event: &MouseExitEvent,
        cx: &mut Context<Self>,
    ) {
        self.cancel_scroll_inertia_for_view(vid);
        let outputs = {
            let Some(view) = self.views.get_mut(&vid) else {
                return;
            };
            let geom = view.geometry();
            view.pointer.on_mouse_exit(
                f32::from(event.position.x),
                f32::from(event.position.y),
                flags(event.modifiers),
                &geom,
            )
        };
        if !outputs.is_empty() {
            for out in outputs {
                self.dispatch_pointer_out_for_view(vid, out);
            }
            cx.notify();
        }
    }

    fn dispatch_kinetic_events_for_view(&mut self, vid: ViewId, events: Vec<KineticWheelEvent>) {
        if events.is_empty() {
            return;
        }
        let Some(routing) = self.routing_context_for_view(vid) else {
            return;
        };
        let outputs: Vec<PointerEventOut> = {
            let Some(view) = self.views.get_mut(&vid) else {
                return;
            };
            events
                .into_iter()
                .filter_map(|ev| {
                    view.pointer
                        .on_wheel(ev.window_x, ev.window_y, ev.wheel, ev.modifiers, routing)
                })
                .collect()
        };
        for out in outputs {
            self.dispatch_pointer_out_for_view(vid, out);
        }
    }

    fn cancel_scroll_inertia_for_view(&mut self, vid: ViewId) {
        let events = {
            let Some(view) = self.views.get_mut(&vid) else {
                return;
            };
            view.scroll_inertia_task = None;
            view.kinetic.cancel()
        };
        self.dispatch_kinetic_events_for_view(vid, events);
    }

    fn cancel_scroll_inertia(&mut self) {
        if let Some(vid) = self.controller.active_view_id() {
            self.cancel_scroll_inertia_for_view(vid);
        }
    }

    fn step_scroll_inertia_for_view(
        &mut self,
        vid: ViewId,
        now: Instant,
        window: &Window,
        cx: &gpui::App,
    ) -> KineticNext {
        let frame_interval = window
            .refresh_interval(cx)
            .unwrap_or(Duration::from_micros(16_667));
        let (events, next) = {
            let Some(view) = self.views.get_mut(&vid) else {
                return KineticNext::Idle;
            };
            view.kinetic.tick(now, frame_interval)
        };
        self.dispatch_kinetic_events_for_view(vid, events);
        if next == KineticNext::Idle
            && let Some(view) = self.views.get_mut(&vid)
        {
            view.scroll_inertia_task = None;
        }
        next
    }

    fn ensure_scroll_inertia_task_for_view(
        &mut self,
        vid: ViewId,
        initial_wait: Duration,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let already_running = self
            .views
            .get(&vid)
            .is_some_and(|view| view.scroll_inertia_task.is_some());
        // If `initial_wait` is zero (explicit Wayland `AxisStop`), replace the sleeping
        // finger-lift timer immediately so kinetic momentum begins without a 26 ms stall.
        if already_running && !initial_wait.is_zero() {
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
                        shell.step_scroll_inertia_for_view(vid, now, window, cx)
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
        if let Some(view) = self.views.get_mut(&vid) {
            view.scroll_inertia_task = Some(task);
        }
    }

    fn handle_scroll_for_view(
        &mut self,
        vid: ViewId,
        event: &ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.modifiers.control
            && !event.modifiers.alt
            && !event.modifiers.platform
            && self.controller.active_view_id() == Some(vid)
        {
            let dy = match event.delta {
                ScrollDelta::Pixels(p) => f32::from(p.y),
                ScrollDelta::Lines(l) => l.y * 40.0,
            };
            if dy.abs() > 0.5 {
                self.zoom_and_persist(Some(if dy > 0.0 { 0.5 } else { -0.5 }), cx);
                return;
            }
        }
        let Some(routing) = self.routing_context_for_view(vid) else {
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
                    let Some(view) = self.views.get_mut(&vid) else {
                        return;
                    };
                    view.kinetic.on_pixel_scroll(
                        Instant::now(),
                        window_x,
                        window_y,
                        dx,
                        dy,
                        touch_phase(event.touch_phase),
                        mods,
                    )
                };
                self.dispatch_kinetic_events_for_view(vid, events);
                match next {
                    KineticNext::Idle => {
                        if let Some(view) = self.views.get_mut(&vid) {
                            view.scroll_inertia_task = None;
                        }
                    }
                    KineticNext::Wait(delay) => {
                        self.ensure_scroll_inertia_task_for_view(vid, delay, window, cx);
                    }
                }
            }
            ScrollDelta::Lines(delta) => {
                self.cancel_scroll_inertia_for_view(vid);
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
                let out = self.views.get_mut(&vid).and_then(|view| {
                    view.pointer
                        .on_wheel(window_x, window_y, wheel, mods, routing)
                });
                if let Some(out) = out {
                    self.dispatch_pointer_out_for_view(vid, out);
                }
            }
        }
    }

    fn handle_pinch_for_view(&mut self, vid: ViewId, event: &PinchEvent) {
        self.cancel_scroll_inertia_for_view(vid);
        let Some(routing) = self.routing_context_for_view(vid) else {
            return;
        };
        let out = self.views.get_mut(&vid).and_then(|view| {
            let kind = match event.phase {
                TouchPhase::Started => {
                    view.pinch_scale = 1.0;
                    GestureKind::PinchBegin
                }
                TouchPhase::Moved => {
                    let prev = view.pinch_scale.max(0.05);
                    let next = (prev + event.delta).max(0.05);
                    view.pinch_scale = next;
                    GestureKind::PinchUpdate {
                        scale: (next / prev).clamp(0.05, 20.0),
                    }
                }
                TouchPhase::Ended | TouchPhase::Cancelled => {
                    view.pinch_scale = 1.0;
                    GestureKind::PinchEnd
                }
            };
            view.pointer.on_gesture(
                f32::from(event.position.x),
                f32::from(event.position.y),
                kind,
                flags(event.modifiers),
                routing,
            )
        });
        if let Some(out) = out {
            self.dispatch_pointer_out_for_view(vid, out);
        }
    }

    fn page_surface_for_view(
        &self,
        vid: ViewId,
        tab_id: Option<omasium_core::TabId>,
        is_focused_pane: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let page_input = self.page_input.clone();
        let page_focus = page_input.read(cx).focus_handle();
        let view = &self.views[&vid];
        view.focused_flag.set(is_focused_pane);
        let canvas_view = view.canvas_view.clone();
        let has_a11y_nodes = view.a11y.document_state().node_count() > 0;
        let a11y_label = if view.title.is_empty() {
            "Web page".to_owned()
        } else {
            view.title.clone()
        };

        div()
            .id(("web-view", vid.raw()))
            .role(Role::WebView)
            .aria_label(a11y_label)
            .when(is_focused_pane, |el| {
                el.track_focus(&page_focus).key_context(PAGE_KEY_CONTEXT)
            })
            .when(is_focused_pane && has_a11y_nodes, |el| {
                el.a11y_synthetic_children(view.a11y.subtree_builder(self.chrome.overlay.is_some()))
            })
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_hidden()
            .when(is_focused_pane, |el| {
                el.on_action(cx.listener(|this, _: &PageCopy, window, cx| {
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
                    let m = e.keystroke.modifiers;
                    let allow_ctrl_k = m.control
                        && !m.shift
                        && !m.alt
                        && !m.platform
                        && e.keystroke.key.eq_ignore_ascii_case("k")
                        && this.is_ctrl_k_passthrough_active();
                    if !allow_ctrl_k
                        && is_shell_shortcut(
                            &e.keystroke.key,
                            m.control,
                            m.shift,
                            m.alt,
                            m.platform,
                        )
                    {
                        return;
                    }
                    this.cancel_scroll_inertia();
                    this.page_input
                        .update(cx, |p, cx| p.handle_key_down(e, window, cx));
                }))
                .on_key_up(cx.listener(|this, e: &KeyUpEvent, window, cx| {
                    let m = e.keystroke.modifiers;
                    let allow_ctrl_k = m.control
                        && !m.shift
                        && !m.alt
                        && !m.platform
                        && e.keystroke.key.eq_ignore_ascii_case("k")
                        && this.is_ctrl_k_passthrough_active();
                    if !allow_ctrl_k
                        && is_shell_shortcut(
                            &e.keystroke.key,
                            m.control,
                            m.shift,
                            m.alt,
                            m.platform,
                        )
                    {
                        return;
                    }
                    this.page_input
                        .update(cx, |p, _| p.handle_key_up(e, window));
                }))
            })
            .on_any_mouse_down(
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.handle_mouse_down_for_view(vid, tab_id, event, window, cx);
                }),
            )
            .on_scroll(cx.listener(move |this, event: &ScrollEvent, window, cx| {
                this.handle_scroll_for_view(vid, event, window, cx);
            }))
            .on_pinch(cx.listener(move |this, event: &PinchEvent, _, _| {
                this.handle_pinch_for_view(vid, event);
            }))
            .child(canvas_view)
    }

    pub(super) fn render_web_viewport_for_tab(
        &mut self,
        tab_id: omasium_core::TabId,
        is_focused_pane: bool,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view_id = self.controller.tab(tab_id).and_then(|t| t.view_id);
        let a11y_sync = if let Some(vid) = view_id {
            let host_ref = self.host.as_ref();
            let mut active_device_lost = false;
            let cmd = if let Some(view) = self.views.get_mut(&vid) {
                if let Some(consumer) = &mut view.gpu_consumer {
                    if let Some(old) = consumer.sync_device_generation() {
                        let _ = window.drop_image(old.image());
                        view.gpu_token = None;
                        view.set_retained_gpu_token(None, window);
                        view.surface.presented = None;
                        active_device_lost = is_focused_pane;
                    }
                    if let Some(popup_consumer) = &mut view.popup_gpu_consumer
                        && let Some(old) = popup_consumer.sync_device_generation()
                    {
                        let _ = window.drop_image(old.image());
                        view.set_popup_gpu_token(None, window);
                    }
                    view.flush_frame_control(host_ref);
                }
                view.a11y.sync_active(window.is_a11y_active())
            } else {
                None
            };
            if active_device_lost {
                self.page_input.update(cx, |p, _| p.set_ready(false));
            }
            cmd.map(|c| (vid, c))
        } else {
            None
        };
        if let Some((vid, cmd)) = a11y_sync {
            self.send_to_view(vid, cmd);
        }

        let view_error = view_id
            .and_then(|vid| self.views.get(&vid))
            .and_then(|v| v.surface.error.clone())
            .or_else(|| {
                is_focused_pane
                    .then(|| self.last_disconnect_error.clone())
                    .flatten()
            });

        let tab_key = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            tab_id.hash(&mut h);
            h.finish() as usize
        };
        if let Some(error) = view_error {
            let retry_entity = cx.entity().downgrade();
            return div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(12.))
                .p(px(20.))
                .child(error)
                .child(
                    div()
                        .id(("retry", tab_key))
                        .role(Role::Button)
                        .aria_label("Reload page")
                        .cursor_pointer()
                        .text_color(rgb(theme.accent))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.focus_tab_pane_if_split(tab_id, window, cx);
                            this.reload_active_tab(window, cx);
                        }))
                        .on_a11y_action(A11yActionKind::Click, move |_, window, cx| {
                            let _ = retry_entity.update(cx, |this, cx| {
                                this.focus_tab_pane_if_split(tab_id, window, cx);
                                this.reload_active_tab(window, cx);
                            });
                        })
                        .child("Reload page · Ctrl R"),
                )
                .into_any_element();
        }

        if let Some((reason, missing)) = view_id
            .and_then(|vid| self.views.get(&vid))
            .and_then(|v| v.accelerated_unavailable.clone())
        {
            return div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .h_full()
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
                        .child(reason),
                )
                .children(missing.into_iter().take(4).map(|item| {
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
                        .child("Reloading in software mode recreates live tabs and discards unsaved form data."),
                )
                .child(
                    div()
                        .id(("reload-software", tab_key))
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
                            this.reload_all_in_software_mode(window, cx);
                        }))
                        .child("Reload in software mode"),
                )
                .into_any_element();
        }

        if let Some(vid) = view_id
            && let Some(view) = self.views.get(&vid)
        {
            let has_frame = view.presented_frame().is_some();
            let is_loading =
                view.busy_state() || self.controller.tab(tab_id).is_some_and(|t| t.is_loading);
            let target_url = self
                .controller
                .tab(tab_id)
                .map(|t| t.current_url.clone())
                .unwrap_or_default();
            let dt_focused = self.devtools_drawer.is_some_and(|d| d.focused);
            let surface =
                self.page_surface_for_view(vid, Some(tab_id), is_focused_pane && !dt_focused, cx);
            if !is_loading && has_frame {
                return surface.into_any_element();
            }
            let host_label = host_from_url(&target_url);
            let display_target = if !host_label.is_empty() {
                host_label
            } else if !target_url.is_empty() {
                target_url.clone()
            } else {
                "page".to_owned()
            };
            let loading_icon = if target_url.starts_with("https://") {
                crate::shell::icons::Icon::Lock
            } else if target_url.starts_with("omasium://") {
                crate::shell::icons::Icon::InternalPage
            } else {
                crate::shell::icons::Icon::Globe
            };
            return div()
                .relative()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .h_full()
                .flex()
                .flex_col()
                .child(surface)
                .child(
                    div()
                        .id(("loading-progress-bar", tab_key))
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(px(2.))
                        .bg(rgb(theme.hairline))
                        .child(
                            div()
                                .h_full()
                                .w(if has_frame { px(260.) } else { px(160.) })
                                .bg(rgb(theme.accent)),
                        ),
                )
                .when(!has_frame, |wrap| {
                    wrap.child(
                        div()
                            .id(("loading-viewport-placeholder", tab_key))
                            .absolute()
                            .inset_0()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap(px(10.))
                            .bg(rgb(theme.background))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(crate::shell::icons::icon_svg(
                                        loading_icon,
                                        16.,
                                        theme.accent,
                                    ))
                                    .child(
                                        div()
                                            .text_size(px(theme.text_ui()))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(rgb(theme.foreground))
                                            .child(format!("Loading {display_target}…")),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(180.))
                                    .h(px(3.))
                                    .rounded(px(2.))
                                    .bg(rgb(theme.hairline))
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .w(px(72.))
                                            .h_full()
                                            .rounded(px(2.))
                                            .bg(rgb(theme.accent)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(6.))
                                    .max_w(px(480.))
                                    .text_size(px(theme.text_meta()))
                                    .text_color(rgb(theme.muted))
                                    .child(div().min_w_0().truncate().child(
                                        if target_url.is_empty() {
                                            "Connecting…".to_owned()
                                        } else {
                                            target_url
                                        },
                                    ))
                                    .child(div().flex_shrink_0().child("· Esc to stop")),
                            ),
                    )
                })
                .into_any_element();
        }

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .text_color(rgb(theme.secondary))
            .child("Waking tab…")
            .into_any_element()
    }

    pub(super) fn render_active_web_viewport(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(tab_id) = self.controller.active_tab_id() else {
            return div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .h_full()
                .into_any_element();
        };
        self.render_web_viewport_for_tab(tab_id, true, theme, window, cx)
    }

    #[allow(dead_code)]
    pub(super) fn render_devtools_surface(
        &mut self,
        devtools_vid: ViewId,
        is_focused: bool,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        if self.views.contains_key(&devtools_vid) {
            self.page_surface_for_view(devtools_vid, None, is_focused, cx)
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.muted))
                .child("Opening Chromium DevTools…")
                .into_any_element()
        }
    }
}

// Chromium event flags. The window executable has no libcef dependency.
pub(crate) fn flags(modifiers: Modifiers) -> u32 {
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
        let layout = PageLayout::new(1, PageBounds::new(0.0, 30.0, 10.0, 8.0), 1.0);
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
            .measure(PageBounds::new(0.0, 30.0, 10.0, 8.0), 2.0)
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

    #[test]
    fn host_router_isolates_multi_window_views_and_teardown() {
        let mut router = HostRouter::default();
        let (mb1, _rx1) = ClientControlMailbox::channel();
        let (mb2, _rx2) = ClientControlMailbox::channel();
        let c1 = router.register_client(mb1, None);
        let c2 = router.register_client(mb2, None);

        router.bind_view(101, c1);
        router.bind_view(102, c1);
        router.bind_view(201, c2);
        assert_eq!(router.view_owner.get(&101), Some(&c1));
        assert_eq!(router.view_owner.get(&201), Some(&c2));

        // Closing Window 2 unregisters only Window 2's views while Window 1 stays intact.
        let closed_c2 = router.unregister_client(c2);
        assert_eq!(closed_c2, vec![201]);
        assert!(!router.view_owner.contains_key(&201));
        assert_eq!(router.view_owner.get(&101), Some(&c1));
        assert_eq!(router.view_owner.get(&102), Some(&c1));

        // Unbinding one view from Window 1 leaves its sibling bound.
        router.unbind_view(101, c1);
        assert!(!router.view_owner.contains_key(&101));
        assert_eq!(router.view_owner.get(&102), Some(&c1));
    }

    #[test]
    fn client_control_mailbox_coalesces_software_paints_and_drops_stale_on_commit() {
        let (mailbox, _rx) = ClientControlMailbox::channel();
        let mk_paint = |view_id: u64, rev: u64, byte: u8| engine::HostMessage {
            packet: HelperPacket::Core(HelperMessage::ViewEvent {
                view_id,
                event: omasium::Event {
                    document: 1,
                    kind: Update::Paint {
                        layout_revision: rev,
                        logical_width: 2,
                        logical_height: 2,
                        scale: 1.0,
                        scale_mode: ScaleMode::Exact,
                        width: 2,
                        height: 2,
                    },
                },
            }),
            pixels: vec![byte; 16],
        };
        mailbox.push(mk_paint(7, 1, 0x11));
        mailbox.push(mk_paint(7, 2, 0x22));
        mailbox.push(mk_paint(7, 3, 0x33));
        mailbox.push(engine::HostMessage {
            packet: HelperPacket::Core(HelperMessage::ViewCreated { view_id: 7 }),
            pixels: Vec::new(),
        });

        let drained = mailbox.drain_now();
        assert_eq!(drained.len(), 2);
        assert!(matches!(
            drained[0].packet,
            HelperPacket::Core(HelperMessage::ViewCreated { view_id: 7 })
        ));
        assert_eq!(drained[1].pixels, vec![0x33; 16]);

        // Pushing paints followed by Committed drops stale paints before the commit.
        mailbox.push(mk_paint(7, 3, 0x44));
        mailbox.push(engine::HostMessage {
            packet: HelperPacket::Core(HelperMessage::ViewEvent {
                view_id: 7,
                event: omasium::Event {
                    document: 2,
                    kind: Update::Committed(omasium::Route::Journal),
                },
            }),
            pixels: Vec::new(),
        });
        let drained2 = mailbox.drain_now();
        assert_eq!(drained2.len(), 1);
        assert!(matches!(
            drained2[0].packet,
            HelperPacket::Core(HelperMessage::ViewEvent {
                view_id: 7,
                event: omasium::Event {
                    document: 2,
                    kind: Update::Committed(_)
                }
            })
        ));
    }
}

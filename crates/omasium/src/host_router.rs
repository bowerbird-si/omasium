//! Process-wide shared `omasium-cef` helper registry, per-window coalescing
//! control mailbox, and multi-window `HostRouter` (`Astra P1 #11`, `Wave A`, `Wave D2`).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use gpui::Task;
use omasium::frame_protocol::ProducerMessage;
use omasium::{RenderMode, Update};
use omasium_engine::ViewId;

use crate::engine;
use crate::shell::host_protocol::{
    ContextMenuEditAction, HelperMessage, HelperPacket, HostCommand, ShieldMode as WireShieldMode,
};

/// Process-wide registry of live shared `omasium-cef` helpers (`Astra P1 #11`).
///
/// Storing `Weak<SharedHost>` means every Browser, Peek, and PiP window in the
/// process attaches to the same persistent Chromium helper (sharing logins,
/// cookies, caches, and GPU context), while the helper still shuts down and
/// reaps automatically the instant the final window closes.
#[derive(Default)]
pub(crate) struct AppCefHost {
    accelerated: Option<Weak<SharedHost>>,
    software: Option<Weak<SharedHost>>,
}

impl AppCefHost {
    pub(crate) fn slot(&self, mode: RenderMode) -> Option<&Weak<SharedHost>> {
        match mode {
            RenderMode::Accelerated => self.accelerated.as_ref(),
            RenderMode::Software => self.software.as_ref(),
        }
    }

    pub(crate) fn set_slot(&mut self, mode: RenderMode, host: Weak<SharedHost>) {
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
pub(crate) struct ClientControlMailbox {
    state: Mutex<ClientControlQueueState>,
    wake_tx: async_channel::Sender<()>,
}

pub(crate) struct ClientControlReceiver {
    mailbox: Arc<ClientControlMailbox>,
    wake_rx: async_channel::Receiver<()>,
}

impl ClientControlMailbox {
    pub(crate) fn channel() -> (Arc<Self>, ClientControlReceiver) {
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

    pub(crate) fn push(&self, msg: engine::HostMessage) {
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

    pub(crate) fn close(&self) {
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
    pub(crate) async fn recv_batch(&self) -> Option<Vec<engine::HostMessage>> {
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

pub(crate) struct WindowHostEndpoint {
    pub(crate) control_mailbox: Arc<ClientControlMailbox>,
    pub(crate) frame_tx: Option<async_channel::Sender<ProducerMessage>>,
    views: BTreeSet<u64>,
}

#[derive(Default)]
pub(crate) struct HostRouter {
    pub(crate) clients: BTreeMap<u64, WindowHostEndpoint>,
    pub(crate) view_owner: BTreeMap<u64, u64>,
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

    pub(crate) fn bind_view(&mut self, view_id: u64, client_id: u64) {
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

pub(crate) type SharedAccelUnavailable = Arc<Mutex<Option<(String, Vec<String>)>>>;

pub(crate) struct SharedHost {
    pub(crate) mode: RenderMode,
    pub(crate) session: Arc<engine::HostSession>,
    pub(crate) accelerated_unavailable: SharedAccelUnavailable,
    pub(crate) projected_native_hosts: usize,
    pub(crate) router: Arc<Mutex<HostRouter>>,
    pub(crate) closed: Arc<AtomicBool>,
}

impl SharedHost {
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn current_accelerated_unavailable(&self) -> Option<(String, Vec<String>)> {
        self.accelerated_unavailable.lock().unwrap().clone()
    }

    pub(crate) fn attach(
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
pub(crate) struct LiveHost {
    pub(crate) shared: Arc<SharedHost>,
    pub(crate) client_id: u64,
    pub(crate) session: Arc<engine::HostSession>,
    // Dropping these tasks disconnects stale control and frame notifications
    // before a replacement helper can start numbering views/documents anew.
    pub(crate) _listener: Task<()>,
    pub(crate) _frame_listener: Option<Task<()>>,
    pub(crate) _release_listener: Option<Task<()>>,
    pub(crate) release_wake_tx: Option<async_channel::Sender<()>>,
    pub(crate) mode: RenderMode,
    pub(crate) target_fps: u32,
    pub(crate) accelerated_unavailable: Option<(String, Vec<String>)>,
    pub(crate) synced_shield_hosts: BTreeSet<String>,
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
pub(crate) type WebHost = LiveHost;

#[allow(dead_code)]
impl LiveHost {
    pub(crate) fn bind_view(&self, view_id: ViewId) {
        self.shared
            .router
            .lock()
            .unwrap()
            .bind_view(view_id.raw(), self.client_id);
    }

    pub(crate) fn unbind_view(&self, view_id: ViewId) {
        self.shared
            .router
            .lock()
            .unwrap()
            .unbind_view(view_id.raw(), self.client_id);
    }

    pub(crate) fn send_command(&self, command: &HostCommand) {
        self.session.send(command);
    }

    pub(crate) fn set_default_shield_mode(&self, mode: WireShieldMode) {
        self.session
            .send(&HostCommand::SetDefaultShieldMode { mode });
    }

    pub(crate) fn set_host_shield_mode(&mut self, host: impl Into<String>, mode: WireShieldMode) {
        let host = host.into().trim().to_ascii_lowercase();
        if host.is_empty() {
            return;
        }
        self.synced_shield_hosts.insert(host.clone());
        self.session
            .send(&HostCommand::SetHostShieldMode { host, mode });
    }

    pub(crate) fn allow_shield_host(&self, host: impl Into<String>, on_site: impl Into<String>) {
        let host = host.into().trim().to_ascii_lowercase();
        let on_site = on_site.into().trim().to_ascii_lowercase();
        if host.is_empty() || on_site.is_empty() {
            return;
        }
        self.session
            .send(&HostCommand::AllowShieldHost { host, on_site });
    }

    pub(crate) fn zap_selector(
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

    pub(crate) fn undo_zap_selector(&self, view_id: ViewId) {
        self.session.send(&HostCommand::UndoZapSelector {
            view_id: view_id.raw(),
        });
    }

    pub(crate) fn query_shield_log(&self, view_id: ViewId) {
        self.session.send(&HostCommand::QueryShieldLog {
            view_id: view_id.raw(),
        });
    }

    pub(crate) fn configure_downloads(
        &self,
        download_dir: impl Into<String>,
        write_origin_xattr: bool,
        ask_where: bool,
    ) {
        self.session.send(&HostCommand::ConfigureDownloads {
            download_dir: download_dir.into(),
            write_origin_xattr,
            ask_where,
        });
    }

    pub(crate) fn pause_download(&self, download_id: u32) {
        self.session
            .send(&HostCommand::PauseDownload { download_id });
    }

    pub(crate) fn resume_download(&self, download_id: u32) {
        self.session
            .send(&HostCommand::ResumeDownload { download_id });
    }

    pub(crate) fn cancel_download(&self, download_id: u32) {
        self.session
            .send(&HostCommand::CancelDownload { download_id });
    }

    pub(crate) fn set_tab_muted(&self, view_id: ViewId, muted: bool) {
        self.session.send(&HostCommand::SetTabMuted {
            view_id: view_id.raw(),
            muted,
        });
    }

    pub(crate) fn set_view_privacy(&self, view_id: ViewId, is_private: bool) {
        self.session.send(&HostCommand::SetViewPrivacy {
            view_id: view_id.raw(),
            is_private,
        });
    }

    pub(crate) fn webauthn_resolve(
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

    pub(crate) fn webauthn_reject(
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

    pub(crate) fn webauthn_fallback_to_chromium(&self, view_id: ViewId, request_id: String) {
        self.session.send(&HostCommand::WebAuthnFallbackToChromium {
            request_id,
            view_id: view_id.raw(),
        });
    }

    pub(crate) fn context_menu_action(&self, view_id: ViewId, action: ContextMenuEditAction) {
        self.session.send(&HostCommand::ContextMenuAction {
            view_id: view_id.raw(),
            action,
        });
    }

    pub(crate) fn set_color_scheme(&self, dark: bool, background_rgb: u32) {
        self.session.send(&HostCommand::SetColorScheme {
            dark,
            background_rgb: background_rgb & 0x00FF_FFFF,
        });
    }

    pub(crate) fn extract_dom_snapshot(&self, view_id: ViewId, request_id: u64) {
        self.session.send(&HostCommand::ExtractDomSnapshot {
            view_id: view_id.raw(),
            request_id,
        });
    }

    pub(crate) fn fetch_reader_image(&self, view_id: ViewId, request_id: u64, url: String) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use omasium::ScaleMode;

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

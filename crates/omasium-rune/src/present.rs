//! Page frames from `omasium-cef` into Rune surfaces, off the UI thread.
//!
//! Accelerated frames stay dmabufs the whole way: the helper names a pool slot, Rune samples it
//! directly on its Vulkan device, and the slot goes back once the GPU is done with it. Software
//! frames are the fallback and move the received BGRA `Vec` into the surface.
use crate::engine::{HostControlReceiver, HostSession};
use crate::shell::host_protocol::{HelperMessage, HelperPacket};
use crate::trace::{self, COUNTERS};
use omasium::frame_protocol::{
    ConsumerCapabilities, ConsumerMessage, DeviceIdentity, FramePublication, FrameSequence,
    GeometryRevision, ModifierCapability, PoolAllocation, PoolGeneration, PoolRebuildReason,
    ProducerMessage, ProducerSync, SessionId, SlotIndex, SurfaceKind,
};
use omasium::{Event, Update};
use omasium_omarchy::OmarchyTheme;
use rune::NativeSurface;
use rune::Waker;
use rune::native_surface::linux::{
    DRM_FORMAT_ARGB8888, DRM_FORMAT_XRGB8888, Dmabuf, DmabufBuffer, DmabufPlane, device_uuid,
    import_formats,
};
use rune::native_surface::{ByteFrame, Format};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, Weak};

/// The largest page side offered to the producer. Rune doesn't report an import limit per
/// modifier; this is the Vulkan 2D limit of every GPU Omasium supports.
const MAX_SIDE: u32 = 16_384;
/// As many slots as the producer ever allocates.
const MAX_SLOTS: u32 = 4;

/// What the background threads tell the UI thread.
pub enum ToUi {
    Packet(Box<HelperPacket>),
    /// Frames can't be shown as dmabufs; the shell restarts the helper in software mode.
    NoDmabuf(String),
    /// The sockets of the helper started as this generation closed.
    Gone(u64),
    Theme(Box<OmarchyTheme>),
    /// The display's refresh rate in Hz.
    Refresh(u32),
}

/// One Rune surface per CEF view, and one for its `<select>` popup. A hidden tab keeps its last
/// frame, so switching to it shows the page at once.
#[derive(Clone)]
pub struct Surfaces {
    map: Arc<Mutex<HashMap<(u64, SurfaceKind), NativeSurface>>>,
    waker: Arc<Mutex<Option<Waker>>>,
    next_frame: Arc<AtomicU64>,
}

impl Surfaces {
    pub fn new() -> Self {
        Self {
            map: Arc::default(),
            waker: Arc::default(),
            next_frame: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn set_waker(&self, waker: Waker) {
        for surface in self.map.lock().unwrap().values() {
            surface.set_waker(waker.clone());
        }
        *self.waker.lock().unwrap() = Some(waker);
    }

    pub fn get(&self, view: u64, kind: SurfaceKind) -> NativeSurface {
        self.map
            .lock()
            .unwrap()
            .entry((view, kind))
            .or_insert_with(|| {
                let surface = NativeSurface::new();
                if let Some(waker) = self.waker.lock().unwrap().clone() {
                    surface.set_waker(waker);
                }
                surface
            })
            .clone()
    }

    pub fn remove(&self, view: u64) {
        let removed = {
            let mut map = self.map.lock().unwrap();
            [SurfaceKind::MainPage, SurfaceKind::Popup].map(|kind| map.remove(&(view, kind)))
        };
        drop(removed);
    }

    pub fn clear_popup(&self, view: u64) {
        let popup = self
            .map
            .lock()
            .unwrap()
            .get(&(view, SurfaceKind::Popup))
            .cloned();
        if let Some(popup) = popup {
            popup.clear();
        }
    }

    /// Frame ids must rise per surface; the helper restarts its own when a pool is rebuilt.
    fn frame_id(&self) -> u64 {
        self.next_frame.fetch_add(1, Relaxed)
    }

    pub fn push_bgra(&self, view: u64, kind: SurfaceKind, width: u32, height: u32, bgra: Vec<u8>) {
        COUNTERS.software_frames.fetch_add(1, Relaxed);
        COUNTERS
            .cpu_upload_bytes
            .fetch_add(bgra.len() as u64, Relaxed);
        let format = match kind {
            SurfaceKind::MainPage => Format::Bgrx,
            SurfaceKind::Popup => Format::Bgra,
        };
        let frame = ByteFrame {
            width,
            height,
            format,
            color: Default::default(),
            planes: [bgra, Vec::new()],
        };
        if let Err(error) = self.get(view, kind).push_bytes(frame, self.frame_id()) {
            eprintln!("omasium-rune: view {view} software frame rejected: {error}");
        }
    }
}

/// What Rune's GPU can import, once its window has a device; `None` before.
pub fn capabilities() -> Option<ConsumerCapabilities> {
    let uuid = device_uuid()?;
    let modifiers: Vec<ModifierCapability> = import_formats()
        .into_iter()
        .filter(|&(fourcc, _)| fourcc == DRM_FORMAT_ARGB8888)
        // `import_formats` lists no plane count. Omasium's frames are single-plane, and a modifier
        // that needs more fails to import, which falls back to software.
        .map(|(_, modifier)| ModifierCapability {
            modifier,
            plane_count: 1,
            sampled_importable: true,
            max_width: MAX_SIDE,
            max_height: MAX_SIDE,
        })
        .collect();
    if modifiers.is_empty() {
        return None;
    }
    Some(ConsumerCapabilities {
        device_name: "Rune".into(),
        driver_name: String::new(),
        driver_info: String::new(),
        backend: "Vulkan".into(),
        is_software_emulated: false,
        max_texture_dimension_2d: MAX_SIDE,
        max_slots: MAX_SLOTS,
        device_identity: Some(DeviceIdentity {
            vendor_id: 0,
            device_id: 0,
            device_uuid: uuid,
            driver_uuid: [0; 16],
        }),
        has_external_memory_fd: true,
        has_external_memory_dma_buf: true,
        has_drm_format_modifier: true,
        has_external_semaphore_fd: true,
        supported_bgra8_modifiers: modifiers,
        missing_guarantees: Vec::new(),
    })
}

/// Hands a pool slot back to the producer when dropped. Rune runs `on_read` only for frames its GPU
/// read; a frame replaced before it was drawn just drops the callback. Owning the release by value
/// covers both, so a skipped frame never leaks a slot.
struct SlotLease {
    host: Weak<HostSession>,
    session: SessionId,
    pool: PoolGeneration,
    slot: SlotIndex,
    sequence: FrameSequence,
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        if let Some(host) = self.host.upgrade() {
            COUNTERS.slots_released.fetch_add(1, Relaxed);
            host.send_frame_control(&ConsumerMessage::SlotReleased {
                session: self.session,
                pool: self.pool,
                slot: self.slot,
                sequence: self.sequence,
            });
        }
    }
}

struct Pool {
    kind: SurfaceKind,
    geometry: GeometryRevision,
    slots: HashMap<SlotIndex, Arc<DmabufBuffer>>,
}

struct Presenter {
    host: Weak<HostSession>,
    surfaces: Surfaces,
    pools: HashMap<(SessionId, PoolGeneration), Pool>,
    ui: Sender<ToUi>,
    waker: Waker,
}

impl Presenter {
    fn fail(&self, reason: String) {
        COUNTERS.import_failures.fetch_add(1, Relaxed);
        let _ = self.ui.send(ToUi::NoDmabuf(reason));
        (self.waker)();
    }

    fn allocate(&mut self, pool: PoolAllocation) {
        COUNTERS.pools.fetch_add(1, Relaxed);
        let formats = import_formats();
        let mut slots = HashMap::new();
        for slot in pool.slots {
            let plane = slot.plane;
            let (Ok(offset), Ok(stride)) =
                (u32::try_from(plane.offset), u32::try_from(plane.stride))
            else {
                return self.fail(format!("slot layout out of range: {plane:?}"));
            };
            // The page is opaque: XRGB saves blending the whole card, where the modifier allows it.
            let opaque = pool.surface == SurfaceKind::MainPage
                && formats.contains(&(DRM_FORMAT_XRGB8888, plane.drm_modifier));
            let fourcc = if opaque {
                DRM_FORMAT_XRGB8888
            } else {
                DRM_FORMAT_ARGB8888
            };
            let buffer = DmabufBuffer::new(
                DmabufPlane {
                    fd: slot.fd,
                    offset,
                    stride,
                    modifier: plane.drm_modifier,
                },
                [plane.width, plane.height],
                fourcc,
            );
            match buffer {
                Ok(buffer) => slots.insert(slot.slot, Arc::new(buffer)),
                Err(reason) => return self.fail(reason),
            };
        }
        // A view shows one generation per surface; the replaced buffers go once Rune lets them go.
        self.pools
            .retain(|(session, _), old| *session != pool.session || old.kind != pool.surface);
        self.pools.insert(
            (pool.session, pool.pool),
            Pool {
                kind: pool.surface,
                geometry: pool.geometry,
                slots,
            },
        );
    }

    fn show(&self, frame: FramePublication) {
        let lease = SlotLease {
            host: self.host.clone(),
            session: frame.session,
            pool: frame.pool,
            slot: frame.slot,
            sequence: frame.sequence,
        };
        let Some(pool) = self.pools.get(&(frame.session, frame.pool)) else {
            return; // From a pool already replaced. Dropping the lease releases the slot.
        };
        let Some(buffer) = pool.slots.get(&frame.slot).cloned() else {
            return;
        };
        let (host, ui, waker) = (self.host.clone(), self.ui.clone(), self.waker.clone());
        let (session, geometry, surface) = (frame.session, pool.geometry, pool.kind);
        let mut dmabuf = Dmabuf::new(buffer).on_read(move |read| {
            if let Err(reason) = read {
                COUNTERS.import_failures.fetch_add(1, Relaxed);
                if let Some(host) = host.upgrade() {
                    host.send_frame_control(&ConsumerMessage::RequestPoolRebuild {
                        session,
                        geometry,
                        surface,
                        reason: PoolRebuildReason::ImportFailed,
                    });
                }
                let _ = ui.send(ToUi::NoDmabuf(reason));
                waker();
            }
            drop(lease);
        });
        if let ProducerSync::SyncFile(fence) = frame.sync {
            dmabuf = dmabuf.acquire_fence(fence);
        }
        let target = self.surfaces.get(frame.session.0, pool.kind);
        match target.push_dmabuf(dmabuf, self.surfaces.frame_id()) {
            Ok(()) => {
                COUNTERS.dmabuf_frames.fetch_add(1, Relaxed);
                trace::once("first_page_frame");
            }
            Err(reason) => self.fail(reason),
        }
    }
}

/// Reads the frame channel until the helper goes away.
pub fn spawn_frames(
    frames: async_channel::Receiver<ProducerMessage>,
    host: Weak<HostSession>,
    surfaces: Surfaces,
    ui: Sender<ToUi>,
    waker: Waker,
) {
    let mut presenter = Presenter {
        host,
        surfaces,
        pools: HashMap::new(),
        ui,
        waker,
    };
    std::thread::Builder::new()
        .name("rune-frames".into())
        .spawn(move || {
            while let Ok(message) = frames.recv_blocking() {
                match message {
                    ProducerMessage::PoolAllocate(pool) => presenter.allocate(pool),
                    ProducerMessage::FrameReady(frame) => presenter.show(frame),
                    ProducerMessage::PoolDestroy { session, pool } => {
                        presenter.pools.remove(&(session, pool));
                    }
                    // Every slot is on screen or on the GPU; releases already unblock it.
                    ProducerMessage::ProducerCongested { .. } => {}
                    ProducerMessage::AcceleratedUnavailable { reason, .. } => {
                        presenter.fail(reason)
                    }
                }
            }
        })
        .expect("spawn frame thread");
}

/// Reads control messages; software paints go straight to their surface.
pub fn spawn_control(
    generation: u64,
    control: HostControlReceiver,
    surfaces: Surfaces,
    ui: Sender<ToUi>,
    waker: Waker,
) {
    std::thread::Builder::new()
        .name("rune-control".into())
        .spawn(move || {
            while let Some(batch) = futures_lite::future::block_on(control.recv_batch()) {
                let mut wake = false;
                for message in batch {
                    if let HelperPacket::Core(HelperMessage::ViewEvent {
                        view_id,
                        event: Event { kind, .. },
                    }) = &message.packet
                    {
                        match *kind {
                            Update::Paint { width, height, .. } => {
                                surfaces.push_bgra(
                                    *view_id,
                                    SurfaceKind::MainPage,
                                    width,
                                    height,
                                    message.pixels,
                                );
                                trace::once("first_page_frame");
                                continue;
                            }
                            Update::PopupPaint { width, height, .. } => {
                                surfaces.push_bgra(
                                    *view_id,
                                    SurfaceKind::Popup,
                                    width,
                                    height,
                                    message.pixels,
                                );
                                continue;
                            }
                            _ => {}
                        }
                    }
                    wake |= ui.send(ToUi::Packet(Box::new(message.packet))).is_ok();
                }
                if wake {
                    waker();
                }
            }
            let _ = ui.send(ToUi::Gone(generation));
            waker();
        })
        .expect("spawn control thread");
}

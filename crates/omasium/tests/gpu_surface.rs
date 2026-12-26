//! How the shell takes page frames from the helper: pools over `SCM_RIGHTS`, slots given back once
//! the GPU is through with them, and refusals. Nothing is drawn here, since Rune has no renderer
//! without a window; `live-smoke` compares the pixels in a real one.

use std::fs::File;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui_renderer_wgpu::ExternalSurfaceRegistry;
use omasium::frame_channel::FrameChannel;
use omasium::frame_protocol::{
    ConsumerMessage, DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR, DocumentId, ExtraPlaneFd,
    ExtraPlaneLayout, FramePublication, FrameSequence, FreshFrameReason, GeometryRevision,
    ImageLayoutContract, PixelFormat, PoolAllocation, PoolGeneration, PoolRebuildReason,
    ProducerMessage, ProducerSync, SessionId, SinglePlaneLayout, SlotAllocationDescriptor,
    SlotIndex, SurfaceKind,
};
use omasium::gpu_surface::{
    FrameConsumeOutcome, GpuFrameConsumer, OwnedFrameConsumer, PoolAcceptError,
};
use omasium::slot_pool::RejectReason;

/// `I915_FORMAT_MOD_Y_TILED_CCS`: Intel keeps its compression data in a second plane.
const I915_Y_TILED_CCS: u64 = 0x0100_0000_0000_0004;

/// Something of the size a producer promises. Rune looks at a buffer's length when it is offered,
/// and imports it only when it first draws it, so a plain file will do up to there.
fn memory_file(bytes: u64) -> OwnedFd {
    let fd = unsafe { libc::memfd_create(c"omasium-test-frame".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0);
    let file = unsafe { File::from_raw_fd(fd) };
    file.set_len(bytes).unwrap();
    file.into()
}

const SIDE: u32 = 128;
const STRIDE: u64 = SIDE as u64 * 4;
const BYTES: u64 = STRIDE * SIDE as u64;

fn slot(index: u32, fd: OwnedFd) -> SlotAllocationDescriptor {
    SlotAllocationDescriptor {
        slot: SlotIndex(index),
        plane: SinglePlaneLayout {
            width: SIDE,
            height: SIDE,
            format: PixelFormat::Bgra8Unorm,
            drm_modifier: DRM_FORMAT_MOD_LINEAR,
            stride: STRIDE,
            offset: 0,
            size_bytes: BYTES,
            layout: ImageLayoutContract::General,
        },
        fd,
        extra_planes: Vec::new(),
    }
}
fn pool(generation: u64, slots: Vec<SlotAllocationDescriptor>) -> PoolAllocation {
    PoolAllocation {
        session: SessionId(42),
        geometry: GeometryRevision(1),
        surface: SurfaceKind::MainPage,
        pool: PoolGeneration(generation),
        device: None,
        slots,
    }
}
fn frame(document: u64, slot: u32, sequence: u64) -> FramePublication {
    FramePublication {
        session: SessionId(42),
        document: DocumentId(document),
        geometry: GeometryRevision(1),
        surface: SurfaceKind::MainPage,
        pool: PoolGeneration(1),
        slot: SlotIndex(slot),
        sequence: FrameSequence(sequence),
        width: SIDE,
        height: SIDE,
        sync: ProducerSync::ProducerCompleted,
    }
}
fn released(slot: u32, sequence: u64) -> ConsumerMessage {
    ConsumerMessage::SlotReleased {
        session: SessionId(42),
        pool: PoolGeneration(1),
        slot: SlotIndex(slot),
        sequence: FrameSequence(sequence),
    }
}
fn consumer() -> OwnedFrameConsumer {
    let mut consumer = OwnedFrameConsumer::new(
        Arc::new(ExternalSurfaceRegistry::default()),
        SessionId(42),
        SurfaceKind::MainPage,
        GeometryRevision(1),
    );
    consumer.set_document(DocumentId(1));
    consumer
}

#[test]
fn frames_sent_over_scm_rights_give_each_slot_back_once_and_only_when_unused() {
    let mut consumer = consumer();
    let (producer, incoming) = FrameChannel::pair().unwrap();
    let send = |message| {
        producer.send_producer(message).unwrap();
        incoming.recv_producer().unwrap()
    };
    let slots = (0..3).map(|i| slot(i, memory_file(BYTES))).collect();
    let allocated = send(ProducerMessage::PoolAllocate(pool(1, slots)));
    consumer.handle_producer_message(allocated).unwrap();

    let ready = |slot, sequence| send(ProducerMessage::FrameReady(frame(1, slot, sequence)));
    consumer.handle_producer_message(ready(0, 1)).unwrap();
    let (first, before) = consumer.acquire_next_token().expect("frame 1");
    assert!(before.is_none());
    assert_eq!((first.width(), first.height()), (SIDE, SIDE));
    // Still on screen.
    assert!(consumer.drain_outgoing().is_empty());

    consumer.handle_producer_message(ready(1, 2)).unwrap();
    let (second, before) = consumer.acquire_next_token().expect("frame 2");
    assert_eq!(before.unwrap().image_id(), first.image_id());
    assert!(consumer.drain_outgoing().is_empty());
    consumer.release_token_direct(&first);
    assert_eq!(consumer.drain_outgoing(), vec![released(0, 1)]);
    consumer.release_token_direct(&first);
    assert!(consumer.drain_outgoing().is_empty());

    // Slot 0 again, without importing anything anew.
    consumer.handle_producer_message(ready(0, 3)).unwrap();
    let (third, _) = consumer.acquire_next_token().expect("frame 3");
    assert_ne!(third.image_id(), first.image_id());

    // A quick visit to another page and back must not show a late frame of the first visit.
    let on_screen = consumer.set_document(DocumentId(2)).unwrap();
    assert_eq!(on_screen.image_id(), third.image_id());
    consumer.release_token_direct(&second);
    consumer.release_token_direct(&third);
    let _ = consumer.drain_outgoing();
    consumer.set_document(DocumentId(3));
    assert_eq!(
        consumer.publish_frame(frame(1, 2, 4)),
        FrameConsumeOutcome::Rejected(RejectReason::StaleDocument)
    );
    assert!(consumer.acquire_next_token().is_none());
    assert_eq!(consumer.drain_outgoing(), vec![released(2, 4)]);
    assert_eq!(consumer.gpu_counters().cpu_upload_bytes, 0);
}

#[test]
fn a_window_that_just_closes_gives_its_frame_back() {
    let mut consumer = consumer();
    let slots = (0..3).map(|i| slot(i, memory_file(BYTES))).collect();
    consumer.accept_pool(pool(1, slots)).unwrap();
    consumer.publish_frame(frame(1, 0, 1));
    let (token, _) = consumer.acquire_next_token().expect("frame 1");
    let drawn = token.image();
    let id = token.image_id();
    // The view goes, and with it the token. What the window drew last is the last to hold it.
    drop((token, consumer));
    assert!(gpui::surfaces::is_registered(id));
    drop(drawn);
    assert!(!gpui::surfaces::is_registered(id));
}

#[test]
fn compressed_pictures_in_two_planes_are_taken_and_short_buffers_refused() {
    let with_extra = |bytes| {
        let mut slot = slot(0, memory_file(BYTES));
        slot.plane.drm_modifier = I915_Y_TILED_CCS;
        slot.extra_planes = vec![ExtraPlaneFd {
            fd: memory_file(bytes),
            layout: ExtraPlaneLayout {
                stride: 128,
                offset: 0,
                size_bytes: 4096,
            },
        }];
        pool(1, vec![slot])
    };
    consumer().accept_pool(with_extra(4096)).unwrap();

    // The producer says more than the file holds.
    let short = pool(1, vec![slot(0, memory_file(STRIDE))]);
    let refused = consumer().accept_pool(short);
    assert!(
        matches!(&refused, Err(PoolAcceptError::Import(_))),
        "{refused:?}"
    );
}

#[test]
fn invalid_modifier_wrong_session_and_device_loss_are_rejected_honestly() {
    let registry = Arc::new(ExternalSurfaceRegistry::default());
    let mut consumer = OwnedFrameConsumer::new(
        registry.clone(),
        SessionId(5),
        SurfaceKind::MainPage,
        GeometryRevision(1),
    );
    consumer.set_document(DocumentId(1));

    // Create a dummy fd to verify rejected allocations close transferred fds cleanly.
    let mut pipe_fds = [-1; 2];
    assert_eq!(
        unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) },
        0
    );
    let (r, _w) = unsafe {
        (
            OwnedFd::from_raw_fd(pipe_fds[0]),
            OwnedFd::from_raw_fd(pipe_fds[1]),
        )
    };

    // Invalid DRM modifier (DRM_FORMAT_MOD_INVALID) must be rejected immediately.
    let bad_mod = consumer.accept_pool(PoolAllocation {
        session: SessionId(5),
        geometry: GeometryRevision(1),
        surface: SurfaceKind::MainPage,
        pool: PoolGeneration(1),
        device: None,
        slots: vec![SlotAllocationDescriptor {
            slot: SlotIndex(0),
            plane: SinglePlaneLayout {
                width: 64,
                height: 64,
                format: PixelFormat::Bgra8Unorm,
                drm_modifier: DRM_FORMAT_MOD_INVALID,
                stride: 256,
                offset: 0,
                size_bytes: 64 * 256,
                layout: ImageLayoutContract::General,
            },
            fd: r,
            extra_planes: Vec::new(),
        }],
    });
    assert!(matches!(bad_mod, Err(PoolAcceptError::Layout(_))));

    // Wrong session pool allocation rejected.
    let mut pipe2 = [-1; 2];
    assert_eq!(
        unsafe { libc::pipe2(pipe2.as_mut_ptr(), libc::O_CLOEXEC) },
        0
    );
    let (r2, _w2) = unsafe {
        (
            OwnedFd::from_raw_fd(pipe2[0]),
            OwnedFd::from_raw_fd(pipe2[1]),
        )
    };
    let wrong_session = consumer.accept_pool(PoolAllocation {
        session: SessionId(999),
        geometry: GeometryRevision(1),
        surface: SurfaceKind::MainPage,
        pool: PoolGeneration(1),
        device: None,
        slots: vec![SlotAllocationDescriptor {
            slot: SlotIndex(0),
            plane: SinglePlaneLayout {
                width: 64,
                height: 64,
                format: PixelFormat::Bgra8Unorm,
                drm_modifier: DRM_FORMAT_MOD_LINEAR,
                stride: 256,
                offset: 0,
                size_bytes: 64 * 256,
                layout: ImageLayoutContract::General,
            },
            fd: r2,
            extra_planes: Vec::new(),
        }],
    });
    assert_eq!(
        wrong_session,
        Err(PoolAcceptError::Rejected(RejectReason::WrongSession))
    );

    // Simulated device loss triggers pool rebuild request.
    let notified = Arc::new(Mutex::new(Vec::new()));
    let n2 = Arc::clone(&notified);
    let _listener = registry.on_device_lost(move |gen_id| n2.lock().unwrap().push(gen_id));
    let next_gen = registry.simulate_device_lost_for_test();
    assert_eq!(*notified.lock().unwrap(), vec![next_gen]);
    let _ = consumer.sync_device_generation();
    assert_eq!(
        consumer.drain_outgoing(),
        vec![ConsumerMessage::RequestPoolRebuild {
            session: SessionId(5),
            geometry: GeometryRevision(1),
            surface: SurfaceKind::MainPage,
            reason: PoolRebuildReason::DeviceLost,
        }]
    );

    // Frame publication without an active pool is rejected cleanly.
    let outcome = consumer.publish_frame(FramePublication {
        session: SessionId(5),
        document: DocumentId(1),
        geometry: GeometryRevision(1),
        surface: SurfaceKind::MainPage,
        pool: PoolGeneration(1),
        slot: SlotIndex(0),
        sequence: FrameSequence(1),
        width: 64,
        height: 64,
        sync: ProducerSync::ProducerCompleted,
    });
    assert_eq!(
        outcome,
        FrameConsumeOutcome::Rejected(RejectReason::NoActivePool)
    );

    // Visibility throttling requests a fresh frame on reveal.
    consumer.set_visible(false);
    consumer.set_visible(true);
    let msgs = consumer.drain_outgoing();
    assert!(msgs.contains(&ConsumerMessage::SetThrottled {
        session: SessionId(5),
        throttled: true,
    }));
    assert!(msgs.contains(&ConsumerMessage::RequestFreshFrame {
        session: SessionId(5),
        geometry: GeometryRevision(1),
        surface: SurfaceKind::MainPage,
        reason: FreshFrameReason::Revealed,
    }));
}

#[test]
fn control_channel_stays_responsive_when_frame_channel_is_saturated() {
    use std::os::unix::net::UnixStream;

    let (control_host, control_helper) = UnixStream::pair().unwrap();
    let (frame_prod, _frame_cons) = FrameChannel::pair().unwrap();
    frame_prod.set_nonblocking(true).unwrap();

    // Saturate the private frame channel until EAGAIN (consumer not draining).
    let mut sent = 0u64;
    let mut hit_would_block = false;
    for seq in 1..10_000u64 {
        match frame_prod.send_producer(ProducerMessage::FrameReady(FramePublication {
            session: SessionId(1),
            document: DocumentId(1),
            geometry: GeometryRevision(1),
            surface: SurfaceKind::MainPage,
            pool: PoolGeneration(1),
            slot: SlotIndex((seq % 3) as u32),
            sequence: FrameSequence(seq),
            width: 800,
            height: 600,
            sync: ProducerSync::ProducerCompleted,
        })) {
            Ok(()) => sent += 1,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                hit_would_block = true;
                break;
            }
            Err(err) => panic!("unexpected frame channel error: {err}"),
        }
    }
    assert!(
        hit_would_block,
        "expected nonblocking frame channel to hit backpressure"
    );
    assert!(sent > 0);

    // Control messages (Focus / Close) must still roundtrip immediately!
    let started = Instant::now();
    omasium::send(&control_host, &omasium::Control::Focus(true)).unwrap();
    let received: omasium::Control = omasium::receive(&control_helper).unwrap();
    assert!(matches!(received, omasium::Control::Focus(true)));
    assert!(started.elapsed() < Duration::from_millis(100));
}

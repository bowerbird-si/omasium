#![cfg(target_os = "linux")]

use std::os::fd::AsFd;
use std::sync::Mutex;

static PROCESS_FD_TEST_LOCK: Mutex<()> = Mutex::new(());

use omasium::gpu::{
    BorrowedDmaBufFrame, BorrowedDmaBufPlane, CropRect, DMA_BUF_SYNC_READ,
    DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED, DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR,
    GpuError, GpuFrameConsumer, GpuFrameProducer, PixelFormat, SlotPool, SlotState,
    SyntheticSourceGenerator, dmabuf, inspect_bgra_frame, open_fd_count,
    render_synthetic_pattern_bgra, validate_borrowed_layout,
};

fn valid_borrowed(fd: i32) -> BorrowedDmaBufFrame {
    BorrowedDmaBufFrame {
        format: PixelFormat::Bgra8888,
        coded_width: 800,
        coded_height: 600,
        visible_rect: CropRect::full(800, 600),
        modifier: DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED,
        plane_count: 1,
        plane: BorrowedDmaBufPlane {
            fd,
            offset: 0,
            stride: 800 * 4,
            size: 800 * 600 * 4,
        },
        extra_planes: [None; 3],
    }
}

#[test]
fn rejects_invalid_drm_modifier_without_guessing_linear() {
    let mut frame = valid_borrowed(3);
    frame.modifier = DRM_FORMAT_MOD_INVALID;
    assert!(matches!(
        validate_borrowed_layout(&frame),
        Err(GpuError::UnsupportedModifier {
            modifier: DRM_FORMAT_MOD_INVALID,
            ..
        })
    ));
}

#[test]
fn rejects_non_single_plane_layouts() {
    for count in [-1, 0, 2, 3, 4] {
        let mut frame = valid_borrowed(3);
        frame.plane_count = count;
        assert!(matches!(
            validate_borrowed_layout(&frame),
            Err(GpuError::UnsupportedPlaneCount {
                expected: 1,
                actual,
            }) if actual == count
        ));
    }
}

#[test]
fn accepts_valid_multi_plane_layouts_and_rejects_malformed_extra_planes() {
    let mut two_plane = valid_borrowed(3);
    two_plane.plane_count = 2;
    two_plane.extra_planes[0] = Some(BorrowedDmaBufPlane {
        fd: 4,
        offset: 800 * 600 * 4,
        stride: 128,
        size: 16_384,
    });
    let validated = validate_borrowed_layout(&two_plane).expect("valid 2-plane Intel CCS layout");
    assert_eq!(validated.plane_count, 2);
    assert_eq!(validated.extra_planes.len(), 1);
    assert_eq!(validated.extra_planes[0].stride, 128);

    // 4 planes valid; 5 planes rejected.
    let mut four_plane = two_plane;
    four_plane.plane_count = 4;
    four_plane.extra_planes[1] = Some(BorrowedDmaBufPlane {
        fd: 5,
        offset: 0,
        stride: 64,
        size: 4096,
    });
    four_plane.extra_planes[2] = Some(BorrowedDmaBufPlane {
        fd: 6,
        offset: 0,
        stride: 64,
        size: 4096,
    });
    assert_eq!(
        validate_borrowed_layout(&four_plane).unwrap().plane_count,
        4
    );

    four_plane.plane_count = 5;
    assert!(matches!(
        validate_borrowed_layout(&four_plane),
        Err(GpuError::UnsupportedPlaneCount { actual: 5, .. })
    ));

    // Negative fd or zero stride on auxiliary plane fails closed.
    let mut bad_extra_fd = two_plane;
    bad_extra_fd.extra_planes[0].as_mut().unwrap().fd = -1;
    assert!(matches!(
        validate_borrowed_layout(&bad_extra_fd),
        Err(GpuError::InvalidLayout(_))
    ));

    let mut bad_extra_stride = two_plane;
    bad_extra_stride.extra_planes[0].as_mut().unwrap().stride = 0;
    assert!(matches!(
        validate_borrowed_layout(&bad_extra_stride),
        Err(GpuError::InvalidLayout(_))
    ));
}

#[test]
fn rejects_invalid_fd_dimensions_crop_and_stride() {
    let mut bad_fd = valid_borrowed(-1);
    assert!(matches!(
        validate_borrowed_layout(&bad_fd),
        Err(GpuError::InvalidLayout(_))
    ));
    bad_fd.plane.fd = 3;
    assert!(validate_borrowed_layout(&bad_fd).is_ok());

    let mut zero_dim = valid_borrowed(3);
    zero_dim.coded_width = 0;
    assert!(matches!(
        validate_borrowed_layout(&zero_dim),
        Err(GpuError::InvalidLayout(_))
    ));

    let mut oob_crop = valid_borrowed(3);
    oob_crop.visible_rect = CropRect {
        x: 100,
        y: 0,
        width: 701,
        height: 600,
    };
    assert!(matches!(
        validate_borrowed_layout(&oob_crop),
        Err(GpuError::InvalidLayout(_))
    ));

    let mut short_stride = valid_borrowed(3);
    short_stride.plane.stride = 800 * 4 - 4;
    assert!(matches!(
        validate_borrowed_layout(&short_stride),
        Err(GpuError::InvalidLayout(_))
    ));

    let mut short_size = valid_borrowed(3);
    short_size.plane.size = 800 * 600 * 4 - 1;
    assert!(matches!(
        validate_borrowed_layout(&short_size),
        Err(GpuError::InvalidLayout(_))
    ));
}

#[test]
fn rejects_non_dmabuf_fd_sync_export_fail_closed() {
    let file = tempfile::tempfile().unwrap();
    let err = dmabuf::export_sync_file(file.as_fd(), DMA_BUF_SYNC_READ).unwrap_err();
    assert!(matches!(err, GpuError::UnsupportedSync(_)), "got {err:?}");
}

#[test]
fn slot_pool_state_machine_protects_held_slots_and_handles_exhaustion() {
    let mut pool = SlotPool::new(1, vec!["slot0", "slot1", "slot2"]);
    assert_eq!(pool.stats().free_slots, 3);

    // Frame 1: Free -> Copying -> Ready -> InUse (held).
    let (g1, idx1, seq1) = pool.begin_copy().unwrap();
    assert_eq!(
        pool.state(idx1),
        Some(SlotState::Copying { sequence: seq1 })
    );
    pool.finish_copy(idx1, seq1).unwrap();
    assert_eq!(pool.state(idx1), Some(SlotState::Ready { sequence: seq1 }));
    let (ag1, aidx1, aseq1) = pool.acquire_latest_ready().unwrap();
    assert_eq!((ag1, aidx1, aseq1), (g1, idx1, seq1));
    assert_eq!(pool.state(idx1), Some(SlotState::InUse { sequence: seq1 }));

    // Frames 2..=20 arrive while slot1 is held; they must NEVER touch `idx1`.
    for _ in 0..20 {
        let (_, idx, seq) = pool.begin_copy().unwrap();
        assert_ne!(idx, idx1, "producer overwrote held InUse slot!");
        pool.finish_copy(idx, seq).unwrap();
    }
    assert_eq!(pool.state(idx1), Some(SlotState::InUse { sequence: seq1 }));
    assert!(pool.stats().superseded_ready > 0);

    // Acquire the remaining two slots so all 3 are InUse -> PoolExhausted.
    let (g2, idx2, _) = pool.acquire_latest_ready().unwrap();
    let (_, idx3, seq3) = pool.begin_copy().unwrap();
    pool.finish_copy(idx3, seq3).unwrap();
    let (g3, aidx3, _) = pool.acquire_latest_ready().unwrap();
    assert_eq!(idx3, aidx3);
    assert!(matches!(pool.begin_copy(), Err(GpuError::PoolExhausted)));

    // Resize / generation bump preserves all InUse slots as retired until release.
    let destroyed = pool.reallocate(vec!["new0", "new1", "new2"]);
    assert!(destroyed.is_empty());
    assert_eq!(pool.generation(), 2);
    assert_eq!(pool.stats().retired_in_use_slots, 3);
    assert_eq!(pool.stats().free_slots, 3);

    // Releasing retired slots returns their old resources cleanly.
    let name = |i: usize| ["slot0", "slot1", "slot2"][i];
    assert_eq!(pool.release(g1, idx1).unwrap(), Some(name(idx1)));
    assert_eq!(pool.release(g2, idx2).unwrap(), Some(name(idx2)));
    assert_eq!(pool.release(g3, idx3).unwrap(), Some(name(idx3)));
    assert_eq!(pool.stats().retired_in_use_slots, 0);

    // Abort restores Copying -> Free.
    let (_, idx_abort, _) = pool.begin_copy().unwrap();
    pool.abort_copy(idx_abort);
    assert_eq!(pool.state(idx_abort), Some(SlotState::Free));
}

#[test]
fn signature_pattern_catches_channel_swap_flip_and_corrupt_barcode() {
    let w = 640;
    let h = 480;
    let mut bgra = render_synthetic_pattern_bgra(w, h, CropRect::full(w, h), 12345);
    let ok = inspect_bgra_frame(&bgra, w, h);
    assert!(ok.corners_ok, "{ok:?}");
    assert!(ok.alpha_ok, "{ok:?}");
    assert_eq!(ok.alpha_mode, "premultiplied");
    assert_eq!(ok.decoded_frame_number, Some(12345));
    assert!(ok.mover_ok, "{ok:?}");

    // Swap R and B channels -> corners must fail.
    let mut swapped = bgra.clone();
    for px in swapped.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let bad_order = inspect_bgra_frame(&swapped, w, h);
    assert!(!bad_order.corners_ok, "R/B swap was not detected!");

    // Vertical flip -> corners must fail.
    let mut flipped = vec![0u8; bgra.len()];
    let row_bytes = (w as usize) * 4;
    for y in 0..h as usize {
        let src = (h as usize - 1 - y) * row_bytes;
        let dst = y * row_bytes;
        flipped[dst..dst + row_bytes].copy_from_slice(&bgra[src..src + row_bytes]);
    }
    assert!(!inspect_bgra_frame(&flipped, w, h).corners_ok);

    // Corrupt a single barcode complement cell -> barcode decode must fail closed.
    let idx = (188 * (w as usize) + (64 + 10)) * 4;
    bgra[idx..idx + 4].copy_from_slice(&[255, 248, 240, 255]);
    let idx_top = (156 * (w as usize) + (64 + 10)) * 4;
    bgra[idx_top..idx_top + 4].copy_from_slice(&[255, 248, 240, 255]);
    assert_eq!(inspect_bgra_frame(&bgra, w, h).decoded_frame_number, None);
}

#[test]
fn hardware_synthetic_dmabuf_crop_sync_and_held_frame_over_1000_overwrites() {
    let _fd_guard = PROCESS_FD_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fds_baseline = open_fd_count().unwrap();

    let mut producer = match GpuFrameProducer::new(3) {
        Ok(p) => p,
        Err(GpuError::NoHardwareGpu(reason)) | Err(GpuError::LoaderUnavailable(reason)) => {
            eprintln!("untested (no hardware Vulkan GPU available): {reason}");
            return;
        }
        Err(e) => panic!("unexpected producer init failure: {e}"),
    };
    let device_id = producer.device_identity().clone();
    assert_ne!(
        device_id.device_type, "cpu",
        "software CPU Vulkan device must never pass hardware proof"
    );

    let mut consumer = GpuFrameConsumer::new_matching(&device_id).unwrap();

    // Use a larger coded surface with a non-zero crop margin filled with
    // CROP_SENTINEL_BGRA to prove exact crop copy on the real GPU.
    let coded_w = 640u32;
    let coded_h = 480u32;
    let visible = CropRect {
        x: 32,
        y: 24,
        width: 576,
        height: 432,
    };
    let mut source_gen =
        SyntheticSourceGenerator::new(coded_w, coded_h, DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED)
            .unwrap();

    // Fail-closed checks against real producer:
    // 1. Unknown/unsupported DRM modifier must be rejected.
    let frame0_pixels = render_synthetic_pattern_bgra(coded_w, coded_h, visible, 1);
    let mut bad_mod = source_gen
        .upload_bgra(&frame0_pixels, visible, true)
        .unwrap();
    bad_mod.modifier = 0x00ab_cdef_0000_1234;
    assert!(matches!(
        producer.copy_from_borrowed(&bad_mod),
        Err(GpuError::UnsupportedModifier { .. })
    ));

    // 2. Real cropped frame #1 copy with async source upload (testing real
    // DMA_BUF_IOCTL_EXPORT_SYNC_FILE -> VkSemaphore wait!).
    let borrowed1 = source_gen
        .upload_bgra(&frame0_pixels, visible, false)
        .unwrap();
    let pub1 = producer.copy_from_borrowed(&borrowed1).unwrap();
    assert_eq!(pub1.layout.width, visible.width);
    assert_eq!(pub1.layout.height, visible.height);
    assert_eq!(producer.resource_stats().live_temp_source_imports, 0);

    // Immediately overwrite the synthetic source DMA-BUF with garbage bytes
    // right after `copy_from_borrowed` returns (simulating aggressive reuse!).
    let garbage = vec![0xAAu8; (coded_w * coded_h * 4) as usize];
    let _ = source_gen.upload_bgra(&garbage, visible, true).unwrap();

    // Consumer imports owned frame #1 on its independent VkDevice and verifies
    // corners, channel order, alpha, crop, and frame number == 1.
    let export1 = producer.acquire_latest_ready().unwrap().unwrap();
    let held_gen = export1.pool_generation;
    let held_slot = export1.slot_index;
    let mut held_image = consumer.import_owned_frame(export1).unwrap();
    let pixels1 = consumer.readback_bgra(&mut held_image).unwrap();
    let insp1 = inspect_bgra_frame(&pixels1, visible.width, visible.height);
    assert!(insp1.corners_ok, "held frame corners failed: {insp1:?}");
    assert!(insp1.alpha_ok, "held frame alpha failed: {insp1:?}");
    assert!(insp1.mover_ok, "held frame mover failed: {insp1:?}");
    assert_eq!(insp1.decoded_frame_number, Some(1));

    // Also verify device-UUID mismatch fails closed on consumer import.
    let fds_at_hold = open_fd_count().unwrap();

    // Hold owned frame #1 across 1,000 later paints while overwriting the
    // single reusable source DMA-BUF after every paint.
    for frame_num in 2u32..=1001u32 {
        let px = render_synthetic_pattern_bgra(coded_w, coded_h, visible, frame_num);
        let borrowed = source_gen.upload_bgra(&px, visible, false).unwrap();
        let published = producer.copy_from_borrowed(&borrowed).unwrap();
        assert_ne!(
            published.slot_index, held_slot,
            "producer reused held slot during paint {frame_num}"
        );
        // Immediately clobber the reusable source DMA-BUF!
        let _ = source_gen.upload_bgra(&garbage, visible, false).unwrap();

        if frame_num % 100 == 0 || frame_num == 1001 {
            let mut exp = producer.acquire_latest_ready().unwrap().unwrap();
            let g = exp.pool_generation;
            let s = exp.slot_index;

            if frame_num == 100 {
                // Verify fail-closed device UUID mismatch once without leaking slot.
                let orig_uuid = exp.device_uuid;
                exp.device_uuid[0] ^= 0xff;
                let err = consumer.import_owned_frame(exp).err().unwrap();
                assert!(matches!(err, GpuError::DeviceMismatch { .. }));
                let _ = orig_uuid;
                producer.release_slot(g, s).unwrap();
                continue;
            }

            let mut img = consumer.import_owned_frame(exp).unwrap();
            let readback = consumer.readback_bgra(&mut img).unwrap();
            let insp = inspect_bgra_frame(&readback, visible.width, visible.height);
            assert!(insp.corners_ok, "frame {frame_num}: {insp:?}");
            assert!(insp.alpha_ok, "frame {frame_num}: {insp:?}");
            assert!(insp.mover_ok, "frame {frame_num}: {insp:?}");
            assert_eq!(insp.decoded_frame_number, Some(frame_num));
            consumer.destroy_imported(img);
            producer.release_slot(g, s).unwrap();
        }
    }

    // Re-read the HELD owned image from GPU memory after 1,000 later paints
    // and assert 100% byte-for-byte immutability!
    let reread = consumer.readback_bgra(&mut held_image).unwrap();
    let insp_after = inspect_bgra_frame(&reread, visible.width, visible.height);
    assert_eq!(
        insp_after.frame_hash_fnv1a64, insp1.frame_hash_fnv1a64,
        "HELD IMAGE MUTATED AFTER 1,000 LATER PAINTS!"
    );
    assert_eq!(insp_after.decoded_frame_number, Some(1));

    // Clean up and verify zero resource or FD leaks.
    consumer.destroy_imported(held_image);
    producer.release_slot(held_gen, held_slot).unwrap();
    let fds_after_hold_release = open_fd_count().unwrap();
    assert!(
        fds_after_hold_release <= fds_at_hold + 1,
        "FD leak across 1,000 paints: at_hold={fds_at_hold}, after={fds_after_hold_release}"
    );

    let stats = producer.resource_stats();
    assert_eq!(stats.live_temp_source_imports, 0);
    assert_eq!(stats.pool.in_use_slots, 0);
    assert_eq!(stats.live_retired_slot_images, 0);
    assert_eq!(consumer.live_imported_images(), 0);

    // Also verify DRM_FORMAT_MOD_LINEAR single-plane path if supported.
    let linear_supported = producer
        .query_single_plane_modifiers()
        .iter()
        .any(|m| m.modifier == DRM_FORMAT_MOD_LINEAR && m.export_and_import_owned);
    if linear_supported {
        let mut linear_gen =
            SyntheticSourceGenerator::new(512, 360, DRM_FORMAT_MOD_LINEAR).unwrap();
        let px = render_synthetic_pattern_bgra(512, 360, CropRect::full(512, 360), 77);
        let b = linear_gen
            .upload_bgra(&px, CropRect::full(512, 360), true)
            .unwrap();
        producer.copy_from_borrowed(&b).unwrap();
        let exp = producer.acquire_latest_ready().unwrap().unwrap();
        let (g, s) = (exp.pool_generation, exp.slot_index);
        let mut img = consumer.import_owned_frame(exp).unwrap();
        let rb = consumer.readback_bgra(&mut img).unwrap();
        let insp = inspect_bgra_frame(&rb, 512, 360);
        assert_eq!(insp.decoded_frame_number, Some(77));
        assert!(insp.corners_ok && insp.alpha_ok);
        consumer.destroy_imported(img);
        producer.release_slot(g, s).unwrap();
    }

    drop(source_gen);
    drop(consumer);
    drop(producer);

    let fds_final = open_fd_count().unwrap();
    assert_eq!(
        fds_final, fds_baseline,
        "Vulkan/DMA-BUF FD count did not return to baseline: baseline={fds_baseline}, final={fds_final}"
    );
}

#[cfg(feature = "cef")]
#[test]
fn cef_accelerated_paint_ownership_over_1000_paints_on_hardware_gpu() {
    use std::path::Path;
    use std::process::Command;

    let _fd_guard = PROCESS_FD_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|s| !s.is_empty());
    let has_render_node = Path::new("/dev/dri/renderD128").exists();
    if !has_wayland || !has_render_node {
        eprintln!(
            "untested (requires Wayland session + /dev/dri/renderD128): wayland={has_wayland}, renderD128={has_render_node}"
        );
        return;
    }

    let helper = Path::new(env!("CARGO_BIN_EXE_omasium-cef"));
    let home = tempfile::Builder::new()
        .prefix("omasium-gpu-test-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = home.path();

    let mut cmd = Command::new(helper);
    omasium::apply_wayland_cef_gpu_env(&mut cmd);
    let output = cmd
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("LANGUAGE", "en_US")
        .env_remove("DISPLAY")
        .env_remove("LD_LIBRARY_PATH")
        .args([
            "--verify-gpu-ownership",
            "--target-later-paints=1000",
            "--deadline-secs=60",
            "--ozone-platform=wayland",
            "--disable-background-networking",
            "--disable-component-update",
            "--disable-sync",
            "--no-first-run",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "omasium-cef --verify-gpu-ownership failed ({}):\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}",
        output.status
    );

    let start = stdout
        .find("OMASIUM_GPU_OWNERSHIP_REPORT_BEGIN\n")
        .expect("missing report begin marker")
        + "OMASIUM_GPU_OWNERSHIP_REPORT_BEGIN\n".len();
    let end = stdout
        .find("\nOMASIUM_GPU_OWNERSHIP_REPORT_END")
        .expect("missing report end marker");
    let json: serde_json::Value = serde_json::from_str(&stdout[start..end]).unwrap();

    for key in [
        "accelerated_callback",
        "layout_validation",
        "source_sync",
        "gpu_import_and_copy",
        "consumer_import_and_channel_order",
        "asymmetric_corners",
        "alpha_preservation",
        "crop_handling",
        "moving_frame_signature",
        "held_frame_over_later_paints",
        "immediate_close_stress",
        "resource_baseline_cleanup",
    ] {
        assert_eq!(
            json["assertions"][key],
            "pass",
            "assertion {key} did not pass:\n{}",
            &stdout[start..end]
        );
    }
    assert!(
        json["later_paints_while_holding"].as_u64().unwrap() >= 1000,
        "expected >= 1000 later paints while holding"
    );
    assert_eq!(json["live_temp_imports_at_end"], 0);
    assert_eq!(json["live_in_use_slots_at_end"], 0);
    assert_eq!(json["live_retired_slots_at_end"], 0);
}

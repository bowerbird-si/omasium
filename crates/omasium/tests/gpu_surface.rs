//! Deterministic Phase 2.4 integration tests covering:
//! 1. Independent synthetic GPU checkerboard under a GPUI overlay (zero CPU upload).
//! 2. Real single-plane BGRA8888 DMA-BUF export -> SCM_RIGHTS transfer ->
//!    GPUI wgpu/Vulkan import -> composite under overlay -> GPU-completion
//!    gated slot release -> slot reuse (on hardware Vulkan GPUs supporting DMA-BUF).
//! 3. Bounded 3-slot pool, rapid A -> B -> A stale rejection, congestion,
//!    device-loss recovery, and control-channel isolation.

use std::ffi::{CStr, CString};
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ash::{ext, khr, vk};
use gpui::{
    AtlasKey, Background, Bounds, ContentMask, Corners, Hsla, PlatformAtlas, PolychromeSprite,
    Quad, RenderImageParams, ScaledPixels, Scene, point, size,
};
use gpui_renderer_wgpu::{OffscreenSurfaceRenderer, SurfaceImportError};
use omasium::frame_channel::FrameChannel;
use omasium::frame_protocol::{
    ConsumerMessage, DRM_FORMAT_MOD_APPLE_TWIDDLED_COMPRESSED, DRM_FORMAT_MOD_INVALID,
    DRM_FORMAT_MOD_LINEAR, DeviceIdentity, DocumentId, FramePublication, FrameSequence,
    FreshFrameReason, GeometryRevision, ImageLayoutContract, PixelFormat, PoolAllocation,
    PoolGeneration, PoolRebuildReason, ProducerMessage, ProducerSync, SessionId, SinglePlaneLayout,
    SlotAllocationDescriptor, SlotIndex, SurfaceKind,
};
use omasium::gpu_surface::{
    AcceleratedStatus, FrameConsumeOutcome, GpuFrameConsumer, OwnedFrameConsumer, PoolAcceptError,
    to_consumer_capabilities,
};
use omasium::slot_pool::RejectReason;
use omasium::surface_check::run_synthetic_checkerboard_check;

fn pixel_at(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let idx = ((y * width + x) * 4) as usize;
    [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
}

fn approx_rgba(actual: [u8; 4], expected: [u8; 4]) -> bool {
    actual
        .into_iter()
        .zip(expected)
        .all(|(a, b)| a.abs_diff(b) <= 3)
}

#[test]
fn synthetic_gpu_checkerboard_renders_under_gpui_overlay_with_zero_cpu_upload() {
    let report = run_synthetic_checkerboard_check().expect("synthetic checkerboard check failed");
    assert_eq!(report.checkerboard, "pass");
    assert_eq!(report.overlay_order, "pass");
    assert_eq!(report.clipping, "pass");
    assert_eq!(report.zero_cpu_upload, "pass");
    assert_eq!(report.gpu_completion_release, "pass");
    assert_eq!(report.cpu_upload_bytes, 0);
    assert!(report.frames_submitted >= 1);
    assert!(report.gpu_completions >= 1);
}

#[test]
fn real_dmabuf_scm_rights_import_composite_overlay_and_slot_reuse() {
    let mut renderer = OffscreenSurfaceRenderer::new().expect("offscreen renderer");
    let caps = to_consumer_capabilities(&renderer.capabilities());
    if !caps.supports_dmabuf_import() {
        let consumer = OwnedFrameConsumer::new(
            renderer.external_surfaces().clone(),
            SessionId(42),
            SurfaceKind::MainPage,
            GeometryRevision(1),
        );
        assert!(matches!(
            consumer.status(),
            AcceleratedStatus::Unavailable { .. }
        ));
        return;
    }

    // Exercise every supported single-plane modifier we care about: linear and,
    // on Asahi M-series, Apple's compressed tiled modifier 0x0c00000000000002.
    let mut modifiers_to_test = Vec::new();
    for preferred in [
        DRM_FORMAT_MOD_LINEAR,
        DRM_FORMAT_MOD_APPLE_TWIDDLED_COMPRESSED,
    ] {
        if caps.supports_modifier(preferred).is_some() {
            modifiers_to_test.push(preferred);
        }
    }
    if modifiers_to_test.is_empty() {
        modifiers_to_test.push(
            caps.supported_bgra8_modifiers
                .iter()
                .find(|m| m.plane_count == 1 && m.sampled_importable)
                .expect("at least one importable modifier")
                .modifier,
        );
    }

    let device_uuid = caps
        .device_identity
        .expect("Vulkan device identity")
        .device_uuid;
    let producer = TestVulkanDmabufProducer::new(device_uuid)
        .expect("failed to create Vulkan DMA-BUF test producer on matching GPU");

    for (run_idx, modifier) in modifiers_to_test.into_iter().enumerate() {
        exercise_dmabuf_modifier_roundtrip(
            &mut renderer,
            &producer,
            SessionId(42 + run_idx as u64),
            modifier,
        );
    }
}

fn exercise_dmabuf_modifier_roundtrip(
    renderer: &mut OffscreenSurfaceRenderer,
    producer: &TestVulkanDmabufProducer,
    session_id: SessionId,
    modifier: u64,
) {
    let registry = renderer.external_surfaces().clone();
    let mut consumer = OwnedFrameConsumer::new(
        registry.clone(),
        session_id,
        SurfaceKind::MainPage,
        GeometryRevision(1),
    );
    consumer.set_document(DocumentId(1));

    let (prod_sock, cons_sock) = FrameChannel::pair().unwrap();
    let width = 128u32;
    let height = 128u32;

    // Allocate 3 real DMA-BUF slots on the independent producer VkDevice and
    // transfer all 3 fds ONCE at pool allocation time over SCM_RIGHTS!
    let mut owned_slots = Vec::new();
    let mut descriptors = Vec::new();
    for idx in 0..3u32 {
        let (slot, fd) = producer.allocate_dmabuf_slot(width, height, modifier);
        descriptors.push(SlotAllocationDescriptor {
            slot: SlotIndex(idx),
            plane: SinglePlaneLayout {
                width: slot.width,
                height: slot.height,
                format: PixelFormat::Bgra8Unorm,
                drm_modifier: slot.modifier,
                stride: slot.stride,
                offset: slot.offset,
                size_bytes: slot.size_bytes,
                layout: ImageLayoutContract::General,
            },
            fd,
            extra_planes: Vec::new(),
        });
        owned_slots.push(slot);
    }

    prod_sock
        .send_producer(ProducerMessage::PoolAllocate(PoolAllocation {
            session: session_id,
            geometry: GeometryRevision(1),
            surface: SurfaceKind::MainPage,
            pool: PoolGeneration(1),
            device: Some(producer.device_identity),
            slots: descriptors,
        }))
        .unwrap();

    let alloc_msg = cons_sock.recv_producer().unwrap();
    consumer
        .handle_producer_message(alloc_msg)
        .unwrap_or_else(|e| panic!("failed to import modifier {modifier:#x}: {e}"));

    // Frame 1 in slot 0: BGRA corners -> verify RGBA channel order!
    producer.write_quadrants_bgra(
        &owned_slots[0],
        [0, 0, 255, 255],   // Red
        [0, 255, 0, 255],   // Green
        [255, 0, 0, 255],   // Blue
        [0, 255, 255, 255], // Yellow
    );
    prod_sock
        .send_producer(ProducerMessage::FrameReady(FramePublication {
            session: session_id,
            document: DocumentId(1),
            geometry: GeometryRevision(1),
            surface: SurfaceKind::MainPage,
            pool: PoolGeneration(1),
            slot: SlotIndex(0),
            sequence: FrameSequence(1),
            width,
            height,
            sync: ProducerSync::ProducerCompleted,
        }))
        .unwrap();
    consumer
        .handle_producer_message(cons_sock.recv_producer().unwrap())
        .unwrap();

    let (token1, prev1) = consumer.acquire_next_token().expect("token for frame 1");
    assert!(prev1.is_none());

    let build_scene = |renderer: &OffscreenSurfaceRenderer, image_id: gpui::ImageId| {
        let key = AtlasKey::Image(RenderImageParams {
            image_id,
            frame_index: 0,
        });
        let tile = renderer
            .atlas()
            .get_or_insert_with(key, &mut || panic!("CPU builder must not run"))
            .unwrap()
            .unwrap();
        let mut scene = Scene::default();
        let full = Bounds {
            origin: point(ScaledPixels(0.0), ScaledPixels(0.0)),
            size: size(ScaledPixels(width as f32), ScaledPixels(height as f32)),
        };
        let overlay = Bounds {
            origin: point(ScaledPixels(48.0), ScaledPixels(48.0)),
            size: size(ScaledPixels(32.0), ScaledPixels(32.0)),
        };
        scene.insert_primitive(PolychromeSprite {
            order: 0,
            pad: 0,
            tile,
            grayscale: false.into(),
            opacity: 1.0,
            bounds: full,
            content_mask: ContentMask { bounds: full },
            corner_radii: Corners::default(),
        });
        scene.insert_primitive(Quad {
            order: 0,
            border_style: gpui::BorderStyle::Solid,
            bounds: overlay,
            content_mask: ContentMask { bounds: full },
            background: Background::from(Hsla {
                h: 0.0,
                s: 0.0,
                l: 1.0,
                a: 1.0,
            }),
            border_color: Hsla::default(),
            corner_radii: Corners::default(),
            border_widths: Default::default(),
        });
        scene.finish();
        scene
    };

    let scene1 = build_scene(renderer, token1.image_id());
    let rgba1 = renderer.render_scene_rgba(&scene1, width, height).unwrap();
    assert!(
        approx_rgba(pixel_at(&rgba1, width, 16, 16), [255, 0, 0, 255]),
        "mod {modifier:#x} TL expected red, got {:?}",
        pixel_at(&rgba1, width, 16, 16)
    );
    assert!(
        approx_rgba(pixel_at(&rgba1, width, 112, 16), [0, 255, 0, 255]),
        "mod {modifier:#x} TR expected green, got {:?}",
        pixel_at(&rgba1, width, 112, 16)
    );
    assert!(
        approx_rgba(pixel_at(&rgba1, width, 16, 112), [0, 0, 255, 255]),
        "mod {modifier:#x} BL expected blue, got {:?}",
        pixel_at(&rgba1, width, 16, 112)
    );
    assert!(
        approx_rgba(pixel_at(&rgba1, width, 112, 112), [255, 255, 0, 255]),
        "mod {modifier:#x} BR expected yellow, got {:?}",
        pixel_at(&rgba1, width, 112, 112)
    );
    assert!(
        approx_rgba(pixel_at(&rgba1, width, 64, 64), [255, 255, 255, 255]),
        "mod {modifier:#x} center overlay expected white, got {:?}",
        pixel_at(&rgba1, width, 64, 64)
    );

    // Slot 0 MUST NOT be released while GPUI still retains token1!
    assert!(consumer.drain_outgoing().is_empty());

    // Frame 2 arrives in slot 1 -> acquire token2, drop token1 -> GPU completion releases slot 0!
    producer.write_quadrants_bgra(
        &owned_slots[1],
        [255, 0, 255, 255], // Magenta
        [255, 255, 0, 255], // Cyan
        [0, 255, 0, 255],   // Green
        [0, 0, 255, 255],   // Red
    );
    prod_sock
        .send_producer(ProducerMessage::FrameReady(FramePublication {
            session: session_id,
            document: DocumentId(1),
            geometry: GeometryRevision(1),
            surface: SurfaceKind::MainPage,
            pool: PoolGeneration(1),
            slot: SlotIndex(1),
            sequence: FrameSequence(2),
            width,
            height,
            sync: ProducerSync::ProducerCompleted,
        }))
        .unwrap();
    consumer
        .handle_producer_message(cons_sock.recv_producer().unwrap())
        .unwrap();
    let (token2, prev2) = consumer.acquire_next_token().expect("token for frame 2");
    assert_eq!(prev2.as_ref().unwrap().image_id(), token1.image_id());

    let scene2 = build_scene(renderer, token2.image_id());
    let rgba2 = renderer.render_scene_rgba(&scene2, width, height).unwrap();
    assert!(
        approx_rgba(pixel_at(&rgba2, width, 16, 16), [255, 0, 255, 255]),
        "mod {modifier:#x} Frame 2 TL expected magenta, got {:?}",
        pixel_at(&rgba2, width, 16, 16)
    );
    assert!(
        approx_rgba(pixel_at(&rgba2, width, 112, 16), [0, 255, 255, 255]),
        "mod {modifier:#x} Frame 2 TR expected cyan, got {:?}",
        pixel_at(&rgba2, width, 112, 16)
    );

    renderer.atlas().remove(&AtlasKey::Image(RenderImageParams {
        image_id: token1.image_id(),
        frame_index: 0,
    }));
    registry.poll_device(true);
    assert_eq!(
        consumer.drain_outgoing(),
        vec![ConsumerMessage::SlotReleased {
            session: session_id,
            pool: PoolGeneration(1),
            slot: SlotIndex(0),
            sequence: FrameSequence(1),
        }]
    );

    // Reuse slot 0 for Frame 3 with ZERO new DMA-BUF imports!
    producer.write_quadrants_bgra(
        &owned_slots[0],
        [0, 255, 255, 255], // Yellow
        [0, 0, 255, 255],   // Red
        [255, 255, 0, 255], // Cyan
        [0, 255, 0, 255],   // Green
    );
    prod_sock
        .send_producer(ProducerMessage::FrameReady(FramePublication {
            session: session_id,
            document: DocumentId(1),
            geometry: GeometryRevision(1),
            surface: SurfaceKind::MainPage,
            pool: PoolGeneration(1),
            slot: SlotIndex(0),
            sequence: FrameSequence(3),
            width,
            height,
            sync: ProducerSync::ProducerCompleted,
        }))
        .unwrap();
    consumer
        .handle_producer_message(cons_sock.recv_producer().unwrap())
        .unwrap();
    let (token3, _) = consumer.acquire_next_token().expect("token for frame 3");
    let scene3 = build_scene(renderer, token3.image_id());
    let rgba3 = renderer.render_scene_rgba(&scene3, width, height).unwrap();
    assert!(
        approx_rgba(pixel_at(&rgba3, width, 16, 16), [255, 255, 0, 255]),
        "mod {modifier:#x} Reused slot 0 Frame 3 TL expected yellow, got {:?}",
        pixel_at(&rgba3, width, 16, 16)
    );

    // Rapid A (doc 1) -> B (doc 2) -> A (doc 3) navigation:
    // Clear displayed frame and reject a late doc-1 frame under doc 3!
    let retired_on_nav = consumer.set_document(DocumentId(2));
    assert_eq!(retired_on_nav.unwrap().image_id(), token3.image_id());
    consumer.release_token_direct(&token2);
    consumer.release_token_direct(&token3);
    registry.poll_device(true);
    let _ = consumer.drain_outgoing();

    consumer.set_document(DocumentId(3));
    let late_doc1 = consumer.publish_frame(FramePublication {
        session: session_id,
        document: DocumentId(1),
        geometry: GeometryRevision(1),
        surface: SurfaceKind::MainPage,
        pool: PoolGeneration(1),
        slot: SlotIndex(2),
        sequence: FrameSequence(4),
        width,
        height,
        sync: ProducerSync::ProducerCompleted,
    });
    assert_eq!(
        late_doc1,
        FrameConsumeOutcome::Rejected(RejectReason::StaleDocument)
    );
    assert!(consumer.acquire_next_token().is_none());
    assert_eq!(
        consumer.drain_outgoing(),
        vec![ConsumerMessage::SlotReleased {
            session: session_id,
            pool: PoolGeneration(1),
            slot: SlotIndex(2),
            sequence: FrameSequence(4),
        }]
    );

    assert_eq!(consumer.gpu_counters().cpu_upload_bytes, 0);

    for slot in owned_slots {
        producer.destroy_slot(slot);
    }
}

/// Independent Vulkan producer that allocates a real single-plane BGRA8888
/// linear DMA-BUF image on its own VkDevice, writes 4 asymmetric colored
/// corners on the GPU, waits for GPU copy completion, and exports a real
/// Linux DMA-BUF `OwnedFd` via `vkGetMemoryFdKHR`.
struct TestVulkanDmabufProducer {
    _entry: ash::Entry,
    instance: ash::Instance,
    device: ash::Device,
    queue: vk::Queue,
    command_pool: vk::CommandPool,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    ext_mem_fd: khr::external_memory_fd::Device,
    ext_drm_mod: ext::image_drm_format_modifier::Device,
    device_identity: DeviceIdentity,
}

struct ExportedSlot {
    image: vk::Image,
    memory: vk::DeviceMemory,
    width: u32,
    height: u32,
    stride: u64,
    offset: u64,
    size_bytes: u64,
    modifier: u64,
}

impl TestVulkanDmabufProducer {
    fn new(target_uuid: [u8; 16]) -> Option<Self> {
        // SAFETY: standard Vulkan instance/device creation for isolated test producer.
        unsafe {
            let entry = ash::Entry::load().ok()?;
            let app_name = CString::new("omasium-test-producer").ok()?;
            let app_info = vk::ApplicationInfo::default()
                .application_name(&app_name)
                .api_version(vk::API_VERSION_1_2);
            let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
            let instance = entry.create_instance(&create_info, None).ok()?;

            let phys_devices = instance.enumerate_physical_devices().ok()?;
            let mut chosen = None;
            for phys in phys_devices {
                let mut id_props = vk::PhysicalDeviceIDProperties::default();
                let (vendor_id, device_id) = {
                    let mut props2 =
                        vk::PhysicalDeviceProperties2::default().push_next(&mut id_props);
                    instance.get_physical_device_properties2(phys, &mut props2);
                    (props2.properties.vendor_id, props2.properties.device_id)
                };
                if id_props.device_uuid == target_uuid {
                    chosen = Some((
                        phys,
                        DeviceIdentity {
                            vendor_id,
                            device_id,
                            device_uuid: id_props.device_uuid,
                            driver_uuid: id_props.driver_uuid,
                        },
                    ));
                    break;
                }
            }
            let (phys, device_identity) = chosen?;

            let qprops = instance.get_physical_device_queue_family_properties(phys);
            let qfamily = qprops
                .iter()
                .position(|q| q.queue_flags.contains(vk::QueueFlags::TRANSFER))?
                as u32;

            let required_exts = [
                khr::external_memory_fd::NAME,
                ext::external_memory_dma_buf::NAME,
                ext::image_drm_format_modifier::NAME,
            ];
            let avail_exts = instance.enumerate_device_extension_properties(phys).ok()?;
            for req in required_exts {
                let has = avail_exts
                    .iter()
                    .any(|p| CStr::from_ptr(p.extension_name.as_ptr()) == req);
                if !has {
                    return None;
                }
            }
            let ext_ptrs: Vec<*const std::ffi::c_char> =
                required_exts.iter().map(|e| e.as_ptr()).collect();
            let priorities = [1.0f32];
            let queue_info = vk::DeviceQueueCreateInfo::default()
                .queue_family_index(qfamily)
                .queue_priorities(&priorities);
            let dev_info = vk::DeviceCreateInfo::default()
                .queue_create_infos(std::slice::from_ref(&queue_info))
                .enabled_extension_names(&ext_ptrs);
            let device = instance.create_device(phys, &dev_info, None).ok()?;
            let queue = device.get_device_queue(qfamily, 0);
            let pool_info = vk::CommandPoolCreateInfo::default()
                .queue_family_index(qfamily)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
            let command_pool = device.create_command_pool(&pool_info, None).ok()?;
            let mem_props = instance.get_physical_device_memory_properties(phys);
            let ext_mem_fd = khr::external_memory_fd::Device::new(&instance, &device);
            let ext_drm_mod = ext::image_drm_format_modifier::Device::new(&instance, &device);

            Some(Self {
                _entry: entry,
                instance,
                device,
                queue,
                command_pool,
                mem_props,
                ext_mem_fd,
                ext_drm_mod,
                device_identity,
            })
        }
    }

    fn find_memory_type(&self, type_bits: u32, flags: vk::MemoryPropertyFlags) -> Option<u32> {
        for i in 0..self.mem_props.memory_type_count {
            let ty = self.mem_props.memory_types[i as usize];
            if (type_bits & (1 << i)) != 0 && ty.property_flags.contains(flags) {
                return Some(i);
            }
        }
        None
    }

    fn allocate_dmabuf_slot(
        &self,
        width: u32,
        height: u32,
        modifier: u64,
    ) -> (ExportedSlot, OwnedFd) {
        unsafe {
            let mut ext_img_info = vk::ExternalMemoryImageCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let modifiers = [modifier];
            let mut mod_list_info = vk::ImageDrmFormatModifierListCreateInfoEXT::default()
                .drm_format_modifiers(&modifiers);
            let img_info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::B8G8R8A8_UNORM)
                .extent(vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(&mut ext_img_info)
                .push_next(&mut mod_list_info);
            let image = self.device.create_image(&img_info, None).unwrap();
            let req = self.device.get_image_memory_requirements(image);
            let mem_type = self
                .find_memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                .or_else(|| {
                    self.find_memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::empty())
                })
                .expect("no suitable memory type for DMA-BUF slot");
            let mut export_alloc = vk::ExportMemoryAllocateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let alloc_info = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(mem_type)
                .push_next(&mut export_alloc)
                .push_next(&mut dedicated);
            let memory = self.device.allocate_memory(&alloc_info, None).unwrap();
            self.device.bind_image_memory(image, memory, 0).unwrap();

            let mut mod_props = vk::ImageDrmFormatModifierPropertiesEXT::default();
            self.ext_drm_mod
                .get_image_drm_format_modifier_properties(image, &mut mod_props)
                .unwrap();
            let layout = self.device.get_image_subresource_layout(
                image,
                vk::ImageSubresource {
                    aspect_mask: vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                    mip_level: 0,
                    array_layer: 0,
                },
            );
            let fd_info = vk::MemoryGetFdInfoKHR::default()
                .memory(memory)
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let raw_fd = self.ext_mem_fd.get_memory_fd(&fd_info).unwrap();
            let fd = OwnedFd::from_raw_fd(raw_fd);

            (
                ExportedSlot {
                    image,
                    memory,
                    width,
                    height,
                    stride: layout.row_pitch,
                    offset: layout.offset,
                    size_bytes: req.size,
                    modifier: mod_props.drm_format_modifier,
                },
                fd,
            )
        }
    }

    /// Uploads a BGRA8888 4-quadrant test image into `slot.image` via GPU
    /// transfer copy, transitions to `VK_IMAGE_LAYOUT_GENERAL`, and waits for
    /// GPU completion (matching Phase 2.3's `ProducerCompleted` contract).
    fn write_quadrants_bgra(
        &self,
        slot: &ExportedSlot,
        top_left_bgra: [u8; 4],
        top_right_bgra: [u8; 4],
        bottom_left_bgra: [u8; 4],
        bottom_right_bgra: [u8; 4],
    ) {
        let mut pixels = vec![0u8; (slot.width * slot.height * 4) as usize];
        for y in 0..slot.height {
            for x in 0..slot.width {
                let c = match (x < slot.width / 2, y < slot.height / 2) {
                    (true, true) => top_left_bgra,
                    (false, true) => top_right_bgra,
                    (true, false) => bottom_left_bgra,
                    (false, false) => bottom_right_bgra,
                };
                let idx = ((y * slot.width + x) * 4) as usize;
                pixels[idx..idx + 4].copy_from_slice(&c);
            }
        }
        unsafe {
            let buf_info = vk::BufferCreateInfo::default()
                .size(pixels.len() as u64)
                .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            let staging = self.device.create_buffer(&buf_info, None).unwrap();
            let req = self.device.get_buffer_memory_requirements(staging);
            let mem_type = self
                .find_memory_type(
                    req.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )
                .unwrap();
            let alloc = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(mem_type);
            let staging_mem = self.device.allocate_memory(&alloc, None).unwrap();
            self.device
                .bind_buffer_memory(staging, staging_mem, 0)
                .unwrap();
            let ptr = self
                .device
                .map_memory(
                    staging_mem,
                    0,
                    pixels.len() as u64,
                    vk::MemoryMapFlags::empty(),
                )
                .unwrap();
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), ptr.cast::<u8>(), pixels.len());
            self.device.unmap_memory(staging_mem);

            let cmd_alloc = vk::CommandBufferAllocateInfo::default()
                .command_pool(self.command_pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1);
            let cmd = self.device.allocate_command_buffers(&cmd_alloc).unwrap()[0];
            let begin = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            self.device.begin_command_buffer(cmd, &begin).unwrap();

            let range = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            let to_dst = vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(slot.image)
                .subresource_range(range);
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_dst],
            );

            let region = vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D {
                    width: slot.width,
                    height: slot.height,
                    depth: 1,
                });
            self.device.cmd_copy_buffer_to_image(
                cmd,
                staging,
                slot.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region],
            );

            let to_general = vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::MEMORY_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(slot.image)
                .subresource_range(range);
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_general],
            );

            self.device.end_command_buffer(cmd).unwrap();
            let fence = self
                .device
                .create_fence(&vk::FenceCreateInfo::default(), None)
                .unwrap();
            let submit = vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&cmd));
            self.device
                .queue_submit(self.queue, &[submit], fence)
                .unwrap();
            self.device
                .wait_for_fences(&[fence], true, u64::MAX)
                .unwrap();
            self.device.destroy_fence(fence, None);
            self.device.free_command_buffers(self.command_pool, &[cmd]);
            self.device.destroy_buffer(staging, None);
            self.device.free_memory(staging_mem, None);
        }
    }

    fn destroy_slot(&self, slot: ExportedSlot) {
        unsafe {
            self.device.destroy_image(slot.image, None);
            self.device.free_memory(slot.memory, None);
        }
    }
}

impl Drop for TestVulkanDmabufProducer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_command_pool(self.command_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

// Helper `TestVulkanDmabufProducer` follows below.

#[test]
fn invalid_modifier_mismatched_device_and_device_loss_are_rejected_honestly() {
    let renderer = OffscreenSurfaceRenderer::new().expect("offscreen renderer");
    let registry = renderer.external_surfaces().clone();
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

    // Mismatched device UUID rejected when DMA-BUF import runs on Vulkan.
    let caps = consumer.capabilities();
    if caps.supports_dmabuf_import() {
        let mut pipe3 = [-1; 2];
        assert_eq!(
            unsafe { libc::pipe2(pipe3.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );
        let (r3, _w3) = unsafe {
            (
                OwnedFd::from_raw_fd(pipe3[0]),
                OwnedFd::from_raw_fd(pipe3[1]),
            )
        };
        let mut wrong_uuid = caps.device_identity.unwrap().device_uuid;
        wrong_uuid[0] ^= 0xff;
        let mismatch = consumer.accept_pool(PoolAllocation {
            session: SessionId(5),
            geometry: GeometryRevision(1),
            surface: SurfaceKind::MainPage,
            pool: PoolGeneration(1),
            device: Some(DeviceIdentity {
                device_uuid: wrong_uuid,
                ..caps.device_identity.unwrap()
            }),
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
                fd: r3,
                extra_planes: Vec::new(),
            }],
        });
        assert!(matches!(
            mismatch,
            Err(PoolAcceptError::Import(
                SurfaceImportError::DeviceMismatch { .. }
            ))
        ));
    }

    // Simulated device loss triggers pool rebuild request.
    let notified = Arc::new(Mutex::new(Vec::new()));
    let n2 = Arc::clone(&notified);
    registry.on_device_lost(move |gen_id| n2.lock().unwrap().push(gen_id));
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

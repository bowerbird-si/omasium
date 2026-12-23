//! Deterministic headless verification of GPUI's external GPU surface
//! composition (`omasium --check-surface` and integration tests).
//!
//! Exercises GPUI's actual `WgpuContext`, `WgpuAtlas`, and `WgpuRendererCore`
//! without requiring a display server or touching the user's compositor.

use gpui::{
    AtlasKey, Background, Bounds, ContentMask, Corners, Hsla, PlatformAtlas, PolychromeSprite,
    Quad, RenderImageParams, ScaledPixels, Scene, point, size,
};
use gpui_renderer_wgpu::OffscreenSurfaceRenderer;
use serde::Serialize;

use crate::frame_protocol::ConsumerCapabilities;
use crate::gpu_probe::{LinuxGpuProbeReport, probe_linux_gpu_backend};
use crate::gpu_surface::{create_synthetic_checkerboard_surface, to_consumer_capabilities};

#[derive(Clone, Debug, Serialize)]
pub struct SurfaceCheckReport {
    pub checkerboard: &'static str,
    pub overlay_order: &'static str,
    pub clipping: &'static str,
    pub zero_cpu_upload: &'static str,
    pub gpu_completion_release: &'static str,
    pub dmabuf_import_supported: bool,
    pub cpu_upload_bytes: u64,
    pub frames_submitted: u64,
    pub gpu_completions: u64,
    pub capabilities: ConsumerCapabilities,
    pub linux_gpu_probe: LinuxGpuProbeReport,
    pub notes: Vec<String>,
}

fn pixel_at(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let idx = ((y * width + x) * 4) as usize;
    [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
}

fn approx_channel(actual: u8, expected: u8) -> bool {
    actual.abs_diff(expected) <= 2
}

fn approx_rgba(actual: [u8; 4], expected: [u8; 4]) -> bool {
    approx_channel(actual[0], expected[0])
        && approx_channel(actual[1], expected[1])
        && approx_channel(actual[2], expected[2])
        && approx_channel(actual[3], expected[3])
}

/// Runs the independent synthetic GPU checkerboard-under-overlay proof on
/// GPUI's real `WgpuRendererCore` and returns a structured report.
pub fn run_synthetic_checkerboard_check() -> Result<SurfaceCheckReport, String> {
    let mut renderer = OffscreenSurfaceRenderer::new().map_err(|e| e.to_string())?;
    let caps = to_consumer_capabilities(&renderer.capabilities());
    let registry = renderer.external_surfaces().clone();

    let width = 256u32;
    let height = 256u32;
    let tile_px = 32u32;

    // Vivid green (0, 255, 0, 255) and vivid blue (0, 0, 255, 255) rendered
    // purely on GPUI's wgpu::Device with zero CPU upload bytes.
    let token = create_synthetic_checkerboard_surface(
        &registry,
        width,
        height,
        tile_px,
        [0.0, 1.0, 0.0, 1.0],
        [0.0, 0.0, 1.0, 1.0],
    )?;

    // Resolve tile through `PlatformAtlas::get_or_insert_with` — the callback
    // MUST NOT run because the key is an external GPU surface.
    let key = AtlasKey::Image(RenderImageParams {
        image_id: token.image_id(),
        frame_index: 0,
    });
    let mut cpu_build_invoked = false;
    let tile = renderer
        .atlas()
        .get_or_insert_with(key.clone(), &mut || {
            cpu_build_invoked = true;
            Ok(None)
        })
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing atlas tile for external GPU surface".to_string())?;
    if cpu_build_invoked {
        return Err("CPU atlas builder was unexpectedly invoked".into());
    }

    // Build a real GPUI Scene:
    // 1. External GPU checkerboard clipped to (16, 16, 224, 224).
    // 2. Solid red GPUI Quad overlay at (64, 64, 128, 128) painted on top.
    let mut scene = Scene::default();
    let full_bounds = Bounds {
        origin: point(ScaledPixels(0.0), ScaledPixels(0.0)),
        size: size(ScaledPixels(width as f32), ScaledPixels(height as f32)),
    };
    let clip_bounds = Bounds {
        origin: point(ScaledPixels(16.0), ScaledPixels(16.0)),
        size: size(ScaledPixels(224.0), ScaledPixels(224.0)),
    };
    let overlay_bounds = Bounds {
        origin: point(ScaledPixels(64.0), ScaledPixels(64.0)),
        size: size(ScaledPixels(128.0), ScaledPixels(128.0)),
    };
    scene.insert_primitive(PolychromeSprite {
        order: 0,
        pad: 0,
        tile,
        grayscale: false.into(),
        opacity: 1.0,
        bounds: full_bounds,
        content_mask: ContentMask {
            bounds: clip_bounds,
        },
        corner_radii: Corners::default(),
    });
    scene.insert_primitive(Quad {
        order: 0,
        border_style: gpui::BorderStyle::Solid,
        bounds: overlay_bounds,
        content_mask: ContentMask {
            bounds: full_bounds,
        },
        background: Background::from(Hsla {
            h: 0.0,
            s: 1.0,
            l: 0.5,
            a: 1.0,
        }),
        border_color: Hsla::default(),
        corner_radii: Corners::default(),
        border_widths: Default::default(),
    });
    scene.finish();

    let rgba = renderer
        .render_scene_rgba(&scene, width, height)
        .map_err(|e| e.to_string())?;

    // Check clipping outside (16, 16, 224, 224).
    let outside = pixel_at(&rgba, width, 4, 4);
    let clipping_ok = approx_rgba(outside, [0, 0, 0, 0]);

    // Check checkerboard tile A (0..32, 0..32) at (20, 20) -> green.
    let tile_a = pixel_at(&rgba, width, 20, 20);
    // Check checkerboard tile B (32..64, 0..32) at (48, 20) -> blue.
    let tile_b = pixel_at(&rgba, width, 48, 20);
    // Check checkerboard tile (32..64, 32..64) at (48, 48) -> green.
    let tile_ab = pixel_at(&rgba, width, 48, 48);
    let checkerboard_ok = approx_rgba(tile_a, [0, 255, 0, 255])
        && approx_rgba(tile_b, [0, 0, 255, 255])
        && approx_rgba(tile_ab, [0, 255, 0, 255]);

    // Check GPUI overlay at (100, 100) -> solid red on top of checkerboard.
    let overlay = pixel_at(&rgba, width, 100, 100);
    let overlay_ok = approx_rgba(overlay, [255, 0, 0, 255]);

    // Verify GPUI removal + GPU completion release.
    renderer.atlas().remove(&key);
    registry.poll_device(true);
    let counters = registry.counters();
    let zero_cpu_ok = counters.cpu_upload_bytes == 0;
    let completion_ok = counters.frames_submitted >= 1
        && counters.gpu_completions >= 1
        && counters.active_bindings == 0;

    let mut notes = Vec::new();
    if !clipping_ok {
        notes.push(format!(
            "clip pixel (4,4) was {outside:?}, expected [0,0,0,0]"
        ));
    }
    if !checkerboard_ok {
        notes.push(format!(
            "checkerboard pixels: tile_a={tile_a:?}, tile_b={tile_b:?}, tile_ab={tile_ab:?}"
        ));
    }
    if !overlay_ok {
        notes.push(format!(
            "overlay pixel (100,100) was {overlay:?}, expected [255,0,0,255]"
        ));
    }
    if !completion_ok {
        notes.push(format!("unexpected completion counters: {counters:?}"));
    }

    let report = SurfaceCheckReport {
        checkerboard: if checkerboard_ok { "pass" } else { "fail" },
        overlay_order: if overlay_ok { "pass" } else { "fail" },
        clipping: if clipping_ok { "pass" } else { "fail" },
        zero_cpu_upload: if zero_cpu_ok { "pass" } else { "fail" },
        gpu_completion_release: if completion_ok { "pass" } else { "fail" },
        dmabuf_import_supported: caps.supports_dmabuf_import(),
        cpu_upload_bytes: counters.cpu_upload_bytes,
        frames_submitted: counters.frames_submitted,
        gpu_completions: counters.gpu_completions,
        capabilities: caps,
        linux_gpu_probe: probe_linux_gpu_backend(),
        notes,
    };

    if checkerboard_ok && overlay_ok && clipping_ok && zero_cpu_ok && completion_ok {
        Ok(report)
    } else {
        Err(serde_json::to_string_pretty(&report).unwrap_or_else(|_| format!("{report:?}")))
    }
}

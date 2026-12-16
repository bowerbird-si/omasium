//! Deterministic verification pattern for Phase 2.3 offscreen GPU proofs.
//!
//! Shared between the local HTML fixture (`fixtures/gpu-ownership.html`),
//! synthetic Vulkan tests, and the standalone consumer verifier. Checks:
//! - 4 asymmetric corner blocks (channel order BGRA vs RGBA, H/V flip, stride)
//! - Alpha strip (transparent A=0, semi-transparent A~128, opaque A=255)
//! - 20-bit moving frame number barcode + 20-bit bitwise complement checksum
//! - Moving indicator bar and full-frame dynamic tint band
//! - Full-frame 64-bit FNV-1a hash for byte-exact held-frame immutability

use serde::{Deserialize, Serialize};

use super::CropRect;

pub const PATTERN_MIN_WIDTH: u32 = 512;
pub const PATTERN_MIN_HEIGHT: u32 = 360;

// Four asymmetric corners in BGRA byte order. Every channel value is distinct
// so R/B swaps, G/B swaps, and horizontal/vertical flips all fail immediately.
pub const CORNER_TL_BGRA: [u8; 4] = [16, 48, 224, 255]; // rgb(224, 48, 16)
pub const CORNER_TR_BGRA: [u8; 4] = [96, 208, 32, 255]; // rgb(32, 208, 96)
pub const CORNER_BL_BGRA: [u8; 4] = [232, 80, 24, 255]; // rgb(24, 80, 232)
pub const CORNER_BR_BGRA: [u8; 4] = [176, 64, 192, 255]; // rgb(192, 64, 176)

pub const CORNER_SIZE: u32 = 48;

// Alpha strip at y = 64..112.
pub const ALPHA_Y_START: u32 = 64;
pub const ALPHA_Y_END: u32 = 112;
pub const ALPHA_TRANSPARENT_X: u32 = 104; // patch x = 64..144, rgba(0, 0, 0, 0)
pub const ALPHA_SEMI_X: u32 = 200; // patch x = 160..240, rgba(64, 160, 224, 0.5)
pub const ALPHA_OPAQUE_X: u32 = 296; // patch x = 256..336, rgba(208, 160, 48, 1.0)
pub const ALPHA_OPAQUE_BGRA: [u8; 4] = [48, 160, 208, 255];
pub const ALPHA_SEMI_STRAIGHT_BGRA: [u8; 4] = [224, 160, 64, 128];
pub const ALPHA_SEMI_PREMUL_BGRA: [u8; 4] = [112, 80, 32, 128];

// 20-bit barcode at y = 144..168, complement at y = 176..200.
pub const BARCODE_BITS: u32 = 20;
pub const BARCODE_X_START: u32 = 64;
pub const BARCODE_CELL_W: u32 = 20;
pub const BARCODE_ROW1_Y: u32 = 156;
pub const BARCODE_ROW2_Y: u32 = 188;
pub const BARCODE_ONE_BGRA: [u8; 4] = [255, 248, 240, 255];
pub const BARCODE_ZERO_BGRA: [u8; 4] = [28, 20, 16, 255];

// Moving indicator bar at y = 220..252, track x = 64..456.
pub const MOVER_Y: u32 = 236;
pub const MOVER_TRACK_X: u32 = 64;
pub const MOVER_TRACK_SPAN: u32 = 360;
pub const MOVER_BAR_W: u32 = 32;
pub const MOVER_BAR_BGRA: [u8; 4] = [24, 144, 240, 255];
pub const MOVER_BG_BGRA: [u8; 4] = [36, 28, 24, 255];

// Sentinel border color used outside `visible_rect` in synthetic crop tests.
pub const CROP_SENTINEL_BGRA: [u8; 4] = [255, 255, 0, 255];

/// Result of inspecting a single readback BGRA frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameInspection {
    pub width: u32,
    pub height: u32,
    pub frame_hash_fnv1a64: String,
    pub corners_ok: bool,
    pub corner_samples_bgra: [[u8; 4]; 4],
    pub transparent_sample_bgra: [u8; 4],
    pub semi_alpha_sample_bgra: [u8; 4],
    pub opaque_sample_bgra: [u8; 4],
    pub alpha_mode: String,
    pub alpha_ok: bool,
    pub decoded_frame_number: Option<u32>,
    pub mover_ok: bool,
    pub detail: Option<String>,
}

/// 64-bit FNV-1a hash over the full BGRA buffer for byte-exact immutability checks.
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn pixel_at(bgra: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let idx = ((y as usize) * (width as usize) + (x as usize)) * 4;
    [bgra[idx], bgra[idx + 1], bgra[idx + 2], bgra[idx + 3]]
}

fn approx_bgra(actual: [u8; 4], expected: [u8; 4], tol: u8) -> bool {
    actual
        .into_iter()
        .zip(expected)
        .all(|(a, e)| a.abs_diff(e) <= tol)
}

fn luma(px: [u8; 4]) -> u16 {
    u16::from(px[0]) + u16::from(px[1]) + u16::from(px[2])
}

/// Inspect a readback BGRA buffer rendered by `fixtures/gpu-ownership.html` or
/// `render_synthetic_pattern_bgra`.
pub fn inspect_bgra_frame(bgra: &[u8], width: u32, height: u32) -> FrameInspection {
    let hash = format!("0x{:016x}", fnv1a_64(bgra));
    let expected_len = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if width < PATTERN_MIN_WIDTH || height < PATTERN_MIN_HEIGHT || bgra.len() != expected_len {
        return FrameInspection {
            width,
            height,
            frame_hash_fnv1a64: hash,
            corners_ok: false,
            corner_samples_bgra: [[0; 4]; 4],
            transparent_sample_bgra: [0; 4],
            semi_alpha_sample_bgra: [0; 4],
            opaque_sample_bgra: [0; 4],
            alpha_mode: "invalid-extent".into(),
            alpha_ok: false,
            decoded_frame_number: None,
            mover_ok: false,
            detail: Some(format!(
                "invalid frame size {}x{} (bytes={})",
                width,
                height,
                bgra.len()
            )),
        };
    }

    // Sample 3 interior points per corner block so row-stride or tiling glitches
    // cannot slip past a single-pixel check.
    let corner_defs = [
        (0u32, 0u32, CORNER_TL_BGRA),
        (width - CORNER_SIZE, 0u32, CORNER_TR_BGRA),
        (0u32, height - CORNER_SIZE, CORNER_BL_BGRA),
        (width - CORNER_SIZE, height - CORNER_SIZE, CORNER_BR_BGRA),
    ];
    let mut corner_samples = [[0u8; 4]; 4];
    let mut corners_ok = true;
    for (idx, (ox, oy, expected)) in corner_defs.into_iter().enumerate() {
        let p1 = pixel_at(bgra, width, ox + 12, oy + 12);
        let p2 = pixel_at(bgra, width, ox + 24, oy + 24);
        let p3 = pixel_at(bgra, width, ox + 36, oy + 36);
        corner_samples[idx] = p2;
        if !(approx_bgra(p1, expected, 4)
            && approx_bgra(p2, expected, 4)
            && approx_bgra(p3, expected, 4))
        {
            corners_ok = false;
        }
    }

    let alpha_y = (ALPHA_Y_START + ALPHA_Y_END) / 2;
    let transparent_px = pixel_at(bgra, width, ALPHA_TRANSPARENT_X, alpha_y);
    let semi_px = pixel_at(bgra, width, ALPHA_SEMI_X, alpha_y);
    let opaque_px = pixel_at(bgra, width, ALPHA_OPAQUE_X, alpha_y);

    let transparent_ok = transparent_px == [0, 0, 0, 0];
    let opaque_ok = approx_bgra(opaque_px, ALPHA_OPAQUE_BGRA, 4);
    let (alpha_mode, semi_ok) = if approx_bgra(semi_px, ALPHA_SEMI_PREMUL_BGRA, 6) {
        ("premultiplied".to_string(), true)
    } else if approx_bgra(semi_px, ALPHA_SEMI_STRAIGHT_BGRA, 6) {
        ("straight".to_string(), true)
    } else if transparent_px[3] == 255 && semi_px[3] == 255 {
        ("opaque-composited".to_string(), false)
    } else {
        ("unexpected".to_string(), false)
    };
    let alpha_ok = transparent_ok && semi_ok && opaque_ok;

    // Decode 20-bit frame number + complement checksum row.
    let mut decoded: u32 = 0;
    let mut barcode_valid = true;
    let mut barcode_err = None;
    for bit in 0..BARCODE_BITS {
        let cx = BARCODE_X_START + bit * BARCODE_CELL_W + BARCODE_CELL_W / 2;
        let top = pixel_at(bgra, width, cx, BARCODE_ROW1_Y);
        let bot = pixel_at(bgra, width, cx, BARCODE_ROW2_Y);
        let top_is_one = luma(top) > 540;
        let top_is_zero = luma(top) < 180;
        let bot_is_one = luma(bot) > 540;
        let bot_is_zero = luma(bot) < 180;
        if top_is_one && bot_is_zero {
            decoded |= 1u32 << bit;
        } else if top_is_zero && bot_is_one {
            // bit 0
        } else {
            barcode_valid = false;
            barcode_err = Some(format!(
                "barcode bit {bit} invalid: top={top:?} bot={bot:?}"
            ));
            break;
        }
    }

    let decoded_frame_number = barcode_valid.then_some(decoded);
    let mover_ok = if let Some(frame_num) = decoded_frame_number {
        let bar_x = MOVER_TRACK_X + ((frame_num.wrapping_mul(17)) % MOVER_TRACK_SPAN);
        let bar_px = pixel_at(bgra, width, bar_x + MOVER_BAR_W / 2, MOVER_Y);
        approx_bgra(bar_px, MOVER_BAR_BGRA, 6)
    } else {
        false
    };

    FrameInspection {
        width,
        height,
        frame_hash_fnv1a64: hash,
        corners_ok,
        corner_samples_bgra: corner_samples,
        transparent_sample_bgra: transparent_px,
        semi_alpha_sample_bgra: semi_px,
        opaque_sample_bgra: opaque_px,
        alpha_mode,
        alpha_ok,
        decoded_frame_number,
        mover_ok,
        detail: barcode_err,
    }
}

/// Render the exact verification pattern into `visible_rect` of a
/// `(coded_width, coded_height)` BGRA buffer, filling any crop margin outside
/// `visible_rect` with `CROP_SENTINEL_BGRA`.
pub fn render_synthetic_pattern_bgra(
    coded_width: u32,
    coded_height: u32,
    visible: CropRect,
    frame_number: u32,
) -> Vec<u8> {
    let mut buf = vec![0u8; (coded_width as usize) * (coded_height as usize) * 4];
    let fill_rect = |buf: &mut [u8], x0: u32, y0: u32, w: u32, h: u32, px: [u8; 4]| {
        for y in y0..(y0 + h).min(coded_height) {
            for x in x0..(x0 + w).min(coded_width) {
                let idx = ((y as usize) * (coded_width as usize) + (x as usize)) * 4;
                buf[idx..idx + 4].copy_from_slice(&px);
            }
        }
    };

    // Fill entire coded surface with crop sentinel first.
    fill_rect(
        &mut buf,
        0,
        0,
        coded_width,
        coded_height,
        CROP_SENTINEL_BGRA,
    );
    // Clear visible area to transparent.
    fill_rect(
        &mut buf,
        visible.x,
        visible.y,
        visible.width,
        visible.height,
        [0, 0, 0, 0],
    );

    let vx = visible.x;
    let vy = visible.y;
    let vw = visible.width;
    let vh = visible.height;

    // 4 asymmetric corners.
    fill_rect(&mut buf, vx, vy, CORNER_SIZE, CORNER_SIZE, CORNER_TL_BGRA);
    fill_rect(
        &mut buf,
        vx + vw - CORNER_SIZE,
        vy,
        CORNER_SIZE,
        CORNER_SIZE,
        CORNER_TR_BGRA,
    );
    fill_rect(
        &mut buf,
        vx,
        vy + vh - CORNER_SIZE,
        CORNER_SIZE,
        CORNER_SIZE,
        CORNER_BL_BGRA,
    );
    fill_rect(
        &mut buf,
        vx + vw - CORNER_SIZE,
        vy + vh - CORNER_SIZE,
        CORNER_SIZE,
        CORNER_SIZE,
        CORNER_BR_BGRA,
    );

    // Alpha strip (premultiplied BGRA, matching Chromium Skia output).
    fill_rect(
        &mut buf,
        vx + 64,
        vy + ALPHA_Y_START,
        80,
        ALPHA_Y_END - ALPHA_Y_START,
        [0, 0, 0, 0],
    );
    fill_rect(
        &mut buf,
        vx + 160,
        vy + ALPHA_Y_START,
        80,
        ALPHA_Y_END - ALPHA_Y_START,
        ALPHA_SEMI_PREMUL_BGRA,
    );
    fill_rect(
        &mut buf,
        vx + 256,
        vy + ALPHA_Y_START,
        80,
        ALPHA_Y_END - ALPHA_Y_START,
        ALPHA_OPAQUE_BGRA,
    );

    // 20-bit barcode + complement.
    for bit in 0..BARCODE_BITS {
        let on = ((frame_number >> bit) & 1) != 0;
        let x = vx + BARCODE_X_START + bit * BARCODE_CELL_W;
        fill_rect(
            &mut buf,
            x,
            vy + 144,
            BARCODE_CELL_W,
            24,
            if on {
                BARCODE_ONE_BGRA
            } else {
                BARCODE_ZERO_BGRA
            },
        );
        fill_rect(
            &mut buf,
            x,
            vy + 176,
            BARCODE_CELL_W,
            24,
            if on {
                BARCODE_ZERO_BGRA
            } else {
                BARCODE_ONE_BGRA
            },
        );
    }

    // Moving bar track and indicator.
    fill_rect(
        &mut buf,
        vx + MOVER_TRACK_X,
        vy + 220,
        MOVER_TRACK_SPAN + MOVER_BAR_W,
        32,
        MOVER_BG_BGRA,
    );
    let bar_x = MOVER_TRACK_X + ((frame_number.wrapping_mul(17)) % MOVER_TRACK_SPAN);
    fill_rect(
        &mut buf,
        vx + bar_x,
        vy + 220,
        MOVER_BAR_W,
        32,
        MOVER_BAR_BGRA,
    );

    // Dynamic tint band across the bulk of the lower half so every frame modifies
    // hundreds of thousands of pixels.
    let r = ((frame_number.wrapping_mul(37)) % 200 + 30) as u8;
    let g = ((frame_number.wrapping_mul(73)) % 200 + 30) as u8;
    let b = ((frame_number.wrapping_mul(113)) % 200 + 30) as u8;
    let band_h = vh.saturating_sub(340);
    if band_h > 0 && vw > 128 {
        fill_rect(
            &mut buf,
            vx + 64,
            vy + 276,
            vw - 128,
            band_h,
            [b, g, r, 255],
        );
    }

    buf
}

//! Pure-Rust vector QR code boolean matrix generator for GPUI rendering
//! (`BWB-1691`, `docs/auth-extensions.md` §4.2).
//!
//! Uses optimal dual-segment QR encoding (`Alphanumeric("FIDO:/")` +
//! `Numeric(<digits>)`) via zero-dependency `qrcodegen` so Hybrid caBLE v2 QR
//! codes remain compact, high-contrast, and scannable at small modal sizes
//! without PNG encoding or external image dependencies.

use crate::cable::FIDO_QR_URI_PREFIX;
use crate::error::WebAuthnError;
use qrcodegen::{QrCode, QrCodeEcc, QrSegment};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Standard ISO/IEC 18004 quiet zone width (4 light modules on each side).
pub const DEFAULT_QUIET_ZONE: usize = 4;

/// QR code error-correction level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QrEccLevel {
    /// ~7% recovery; recommended for CTAP 2.2 FIDO QR codes for maximum module size.
    #[default]
    Low,
    /// ~15% recovery.
    Medium,
    /// ~25% recovery.
    Quartile,
    /// ~30% recovery.
    High,
}

impl From<QrEccLevel> for QrCodeEcc {
    fn from(level: QrEccLevel) -> Self {
        match level {
            QrEccLevel::Low => Self::Low,
            QrEccLevel::Medium => Self::Medium,
            QrEccLevel::Quartile => Self::Quartile,
            QrEccLevel::High => Self::High,
        }
    }
}

/// Horizontal run of contiguous dark modules `(x, y, width)` in module coordinates,
/// enabling batched vector quad painting in GPUI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QrModuleRun {
    pub x: usize,
    pub y: usize,
    pub width: usize,
}

/// Exact ISO/IEC 18004 QR code boolean module matrix ready for native GPUI vector painting.
#[derive(Clone, PartialEq, Eq)]
pub struct QrMatrix {
    /// Width and height of the core QR symbol (excluding quiet zone).
    pub size: usize,
    /// Row-major module bits (`modules[y * size + x] == true` => dark module).
    pub modules: Vec<bool>,
    /// Light-module quiet zone border width on each side (standard = 4).
    pub quiet_zone: usize,
    /// ISO/IEC 18004 QR version (`1..=40`).
    pub version: u8,
    /// Error-correction level used to generate the symbol.
    pub ecc: QrEccLevel,
}

impl QrMatrix {
    /// Encode a CTAP 2.2 `FIDO:/<digits>` URI using optimal Alphanumeric + Numeric
    /// QR segments with [`QrEccLevel::Low`] and standard 4-module quiet zone.
    pub fn encode_fido_uri(uri: &str) -> Result<Self, WebAuthnError> {
        Self::encode_fido_uri_with_ecc(uri, QrEccLevel::Low)
    }

    /// Encode a CTAP 2.2 `FIDO:/<digits>` URI with an explicit error-correction level.
    pub fn encode_fido_uri_with_ecc(uri: &str, ecc: QrEccLevel) -> Result<Self, WebAuthnError> {
        let digits = uri
            .strip_prefix(FIDO_QR_URI_PREFIX)
            .ok_or_else(|| WebAuthnError::Qr {
                reason: "FIDO QR URI must start with 'FIDO:/'".to_owned(),
            })?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(WebAuthnError::Qr {
                reason: "FIDO QR URI payload after 'FIDO:/' must be non-empty ASCII digits"
                    .to_owned(),
            });
        }

        let segments = [
            QrSegment::make_alphanumeric(FIDO_QR_URI_PREFIX),
            QrSegment::make_numeric(digits),
        ];
        let qr =
            QrCode::encode_segments(&segments, ecc.into()).map_err(|err| WebAuthnError::Qr {
                reason: format!("FIDO QR URI exceeded QR capacity: {err}"),
            })?;
        Ok(Self::from_qrcode(&qr, ecc))
    }

    /// Encode arbitrary UTF-8 text into a [`QrMatrix`].
    pub fn encode_text(text: &str, ecc: QrEccLevel) -> Result<Self, WebAuthnError> {
        if text.is_empty() {
            return Err(WebAuthnError::Qr {
                reason: "QR text cannot be empty".to_owned(),
            });
        }
        let qr = QrCode::encode_text(text, ecc.into()).map_err(|err| WebAuthnError::Qr {
            reason: format!("QR text exceeded capacity: {err}"),
        })?;
        Ok(Self::from_qrcode(&qr, ecc))
    }

    fn from_qrcode(qr: &QrCode, ecc: QrEccLevel) -> Self {
        let size = usize::try_from(qr.size()).unwrap_or(0);
        let mut modules = Vec::with_capacity(size * size);
        for y in 0..qr.size() {
            for x in 0..qr.size() {
                modules.push(qr.get_module(x, y));
            }
        }
        Self {
            size,
            modules,
            quiet_zone: DEFAULT_QUIET_ZONE,
            version: qr.version().value(),
            ecc,
        }
    }

    /// Query a module inside the core QR symbol (`0..size`). Returns `false` if out of bounds.
    #[must_use]
    pub fn get(&self, x: usize, y: usize) -> bool {
        if x >= self.size || y >= self.size {
            return false;
        }
        self.modules[y * self.size + x]
    }

    /// Total width/height in modules including the quiet zone border on both sides.
    #[must_use]
    pub const fn size_with_quiet_zone(&self) -> usize {
        self.size + 2 * self.quiet_zone
    }

    /// Query a module in quiet-zone-inclusive coordinates (`0..size_with_quiet_zone()`).
    ///
    /// Always returns `false` (light module) inside the quiet zone border.
    #[must_use]
    pub fn get_with_quiet_zone(&self, x: usize, y: usize) -> bool {
        let Some(inner_x) = x.checked_sub(self.quiet_zone) else {
            return false;
        };
        let Some(inner_y) = y.checked_sub(self.quiet_zone) else {
            return false;
        };
        self.get(inner_x, inner_y)
    }

    /// Count of dark (`true`) modules in the symbol.
    #[must_use]
    pub fn dark_module_count(&self) -> usize {
        self.modules.iter().filter(|&&m| m).count()
    }

    /// Return run-length merged horizontal spans of dark modules for fast GPUI quad painting.
    ///
    /// When `include_quiet_zone_offset` is `true`, `(x, y)` coordinates are offset by `quiet_zone`.
    #[must_use]
    pub fn dark_module_runs(&self, include_quiet_zone_offset: bool) -> Vec<QrModuleRun> {
        let offset = if include_quiet_zone_offset {
            self.quiet_zone
        } else {
            0
        };
        let mut runs = Vec::new();
        for y in 0..self.size {
            let mut x = 0;
            while x < self.size {
                if !self.get(x, y) {
                    x += 1;
                    continue;
                }
                let start_x = x;
                while x < self.size && self.get(x, y) {
                    x += 1;
                }
                runs.push(QrModuleRun {
                    x: start_x + offset,
                    y: y + offset,
                    width: x - start_x,
                });
            }
        }
        runs
    }

    /// Verify that the matrix has valid dimensions (`17 + 4*version`), exact module count,
    /// and all three ISO/IEC 18004 7×7 finder patterns (top-left, top-right, bottom-left).
    #[must_use]
    pub fn has_valid_structure(&self) -> bool {
        let expected_size = 17usize + 4 * usize::from(self.version);
        if self.version == 0
            || self.version > 40
            || self.size != expected_size
            || self.modules.len() != self.size * self.size
            || self.size < 21
        {
            return false;
        }
        self.has_finder_pattern_at(0, 0)
            && self.has_finder_pattern_at(self.size - 7, 0)
            && self.has_finder_pattern_at(0, self.size - 7)
    }

    fn has_finder_pattern_at(&self, origin_x: usize, origin_y: usize) -> bool {
        for dy in 0..7 {
            for dx in 0..7 {
                let on_outer_border = dx == 0 || dx == 6 || dy == 0 || dy == 6;
                let on_inner_core = (2..=4).contains(&dx) && (2..=4).contains(&dy);
                let expected = on_outer_border || on_inner_core;
                if self.get(origin_x + dx, origin_y + dy) != expected {
                    return false;
                }
            }
        }
        true
    }
}

impl fmt::Debug for QrMatrix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QrMatrix")
            .field("size", &self.size)
            .field("version", &self.version)
            .field("quiet_zone", &self.quiet_zone)
            .field("ecc", &self.ecc)
            .field("dark_modules", &self.dark_module_count())
            .finish()
    }
}

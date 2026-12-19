//! Native GPUI Reader Mode, `DocumentAst` block/inline renderer, offline `.md`
//! Reading List parser, and `Copy as Markdown` emitter (`docs/reader.md`).
//!
//! Renders `omasium_extract::DocumentAst` natively in GPUI using the live Omarchy
//! theme (`theme.rs`) with zero Chromium renderers for offline Reading List items
//! and instant zero-reload switching between Rendered, Raw Markdown (`Ctrl+Alt+M`),
//! and Live Page (`Ctrl+Alt+R`). Also powers live split Markdown preview inside the
//! Maximized `Note` tab (`Ctrl+Alt+E`).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, DispatchPhase, Entity, FontStyle, FontWeight, HighlightStyle,
    HitboxBehavior, Image, ImageFormat, ImageSource, InteractiveText, ObjectFit, RenderOnce, Role,
    ScrollDelta, ScrollEvent, ScrollHandle, SharedString, StrikethroughStyle, StyledText,
    UnderlineStyle, Window, canvas, div, img, point, prelude::*, px, relative, rgb,
};
use omasium::Route;
use omasium::accessibility::{A11yDocumentState, A11yRole};
use omasium_config::{
    PanelTab, ReaderConfig, ReaderCopyFormat, ReaderDefaultMode, ReaderFontFamily,
};
use omasium_core::TabId;
use omasium_engine::ViewId;
use omasium_extract::{
    AdapterKind, AlertKind, Block, Confidence, DocumentAst, DocumentMetadata, ExtractMode,
    ExtractOptions, ExtractResult, ExtractionReport, FootnoteDefinition, HeaderFormat,
    HeadingOutlineEntry, Inline, ListItem, TableAlign, emit_markdown, extract_html,
};

use crate::{Shell, Theme};

use super::cef_engine::Page;
use super::host_protocol::{MAX_READER_IMAGE_BYTES, base64_decode};
use super::icons::{Icon, detect_image_format, icon_svg, keybind_tooltip};
use super::origin::{canonical_url, host_from_url};

/// Minimum and maximum adjustable Reader typography size (`[` / `]`).
pub const READER_MIN_FONT_SIZE: f32 = 12.0;
pub const READER_MAX_FONT_SIZE: f32 = 28.0;

/// Maximum cached live DOM snapshots kept in GPUI memory across open tabs.
pub const MAX_CACHED_DOM_SNAPSHOTS: usize = 12;

/// Maximum decoded Reader Mode figure images kept in the LRU cache (`BWB-1578`).
pub const MAX_READER_IMAGE_CACHE_ENTRIES: usize = 32;

/// Total encoded-byte memory budget for cached Reader Mode figure images (32 MiB).
pub const MAX_READER_IMAGE_CACHE_TOTAL_BYTES: usize = 32 * 1024 * 1024;

/// Maximum unique remote figure images requested per article in Reader Mode.
pub const MAX_READER_FIGURES_PER_ARTICLE: usize = 24;

/// Internal URI for the compiled `omasium://journal/` embedded SVG illustration.
pub const JOURNAL_INLINE_FIGURE_URI: &str = "omasium-inline://journal/figure-0.svg";

/// Maximum displayed figure height in Reader Mode before clamping (logical px).
const READER_FIGURE_MAX_HEIGHT_PX: f32 = 520.0;

/// Discrete mouse-wheel line step in Reader Mode, matching CEF's `40.0 px/line` in `web.rs`.
pub const READER_LINE_SCROLL_PX: f32 = 40.0;

/// Apply a vertical scroll delta (in logical pixels, GPUI sign convention where negative
/// scrolls downward) to `scroll_handle`, clamped cleanly to `[-max_offset.y, 0.0]`.
///
/// Returns `(moved, hit_boundary)` so kinetic coasting can stop cleanly at top/bottom.
#[must_use]
pub fn apply_reader_vertical_scroll_delta(scroll_handle: &ScrollHandle, dy: f32) -> (bool, bool) {
    if !dy.is_finite() || dy == 0.0 {
        return (false, false);
    }
    let current = scroll_handle.offset();
    let max_y = f32::from(scroll_handle.max_offset().y).max(0.0);
    let current_y = f32::from(current.y);
    let next_y = (current_y + dy).clamp(-max_y, 0.0);
    let moved = (next_y - current_y).abs() > 0.01;
    let hit_boundary = (dy > 0.0 && next_y >= -0.01) || (dy < 0.0 && next_y <= -max_y + 0.01);
    if moved {
        scroll_handle.set_offset(point(current.x, px(next_y)));
    }
    (moved, hit_boundary)
}

/// Returns `true` when `event` is a predominantly horizontal scroll gesture that should
/// pass through to `.overflow_x_scroll()` code blocks or tables rather than driving
/// Reader Mode's vertical kinetic scroller.
#[must_use]
pub fn is_predominantly_horizontal_scroll(event: &ScrollEvent) -> bool {
    let (dx, dy) = match event.delta {
        ScrollDelta::Pixels(delta) => (f32::from(delta.x), f32::from(delta.y)),
        ScrollDelta::Lines(delta) => (delta.x, delta.y),
    };
    dx.is_finite() && dy.is_finite() && dx.abs() > 0.0 && dx.abs() > dy.abs()
}

/// Resolve a clicked Reader Mode hyperlink (absolute or relative to `base_url`) into a
/// safe navigable [`Page`], rejecting unsafe schemes (`javascript:`, `data:`, `file:`).
#[must_use]
pub fn resolve_reader_navigation_page(href: &str, base_url: Option<&str>) -> Option<Page> {
    let trimmed = href.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("omasium://")
    {
        return Page::resolve(trimmed);
    }
    // Reject explicit non-navigable schemes (`mailto:`, `javascript:`, `data:`, `blob:`, `tel:`).
    if let Some(colon) = trimmed.find(':') {
        let before = &trimmed[..colon];
        if !before.is_empty()
            && !before.contains('/')
            && !before.contains('?')
            && !before.contains('#')
        {
            return None;
        }
    }
    let base = base_url?.trim();
    let scheme_end = base.find("://")?;
    let scheme = &base[..scheme_end];
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    if trimmed.starts_with("//") {
        return Page::resolve(&format!("{scheme}:{trimmed}"));
    }
    let after_scheme = &base[scheme_end + 3..];
    let origin_len = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let origin = &base[..scheme_end + 3 + origin_len];
    if trimmed.starts_with('/') {
        return Page::resolve(&format!("{origin}{trimmed}"));
    }
    let path_without_q = base.split(['?', '#']).next().unwrap_or(base);
    let dir = match path_without_q.rfind('/') {
        Some(idx) if idx >= scheme_end + 3 => &path_without_q[..=idx],
        _ => origin,
    };
    let joined = if dir.ends_with('/') {
        format!("{dir}{trimmed}")
    } else {
        format!("{dir}/{trimmed}")
    };
    Page::resolve(&joined)
}

// ---------------------------------------------------------------------------
// Live DOM Snapshot Cache & Generation-Safe Request Tracking (`BWB-1578`)
// ---------------------------------------------------------------------------

/// Cached post-JS DOM + `getComputedStyle` snapshot captured from `omasium-cef`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedDomSnapshot {
    pub url: String,
    pub title: String,
    pub html: String,
    pub selection_html: Option<String>,
    pub truncated: bool,
}

/// Action to complete once an in-flight `HostCommand::ExtractDomSnapshot` resolves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingSnapshotIntent {
    Automatic {
        tab_id: TabId,
    },
    /// Populate or refresh Reader Mode for `tab_id`.
    EnterReader {
        tab_id: TabId,
        target_view_mode: ReaderViewMode,
    },
    /// Copy canonical GFM Markdown (`Ctrl+Shift+M`) directly from a live page.
    CopyMarkdown {
        tab_id: TabId,
        copy_format: ReaderCopyFormat,
    },
    /// Save a live page to the Reading List (`Ctrl+Alt+D`).
    SaveToReadingList {
        tab_id: TabId,
        explicit_private_consent: bool,
    },
}

/// Tracked in-flight `ExtractDomSnapshot` request guarded by `(request_id, view_id, generation, url)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingDomSnapshotRequest {
    pub request_id: u64,
    pub view_id: ViewId,
    pub expected_url: String,
    pub generation: u64,
    pub intent: PendingSnapshotIntent,
}

/// Resolution outcome for an incoming `HelperExtensionEvent::DomSnapshotReady`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotResolution {
    /// Response belonged to a navigated-away, superseded, or closed view — discard.
    Stale,
    /// Fresh, valid DOM snapshot ready for `omasium_extract::extract_html`.
    Ready {
        request: PendingDomSnapshotRequest,
        snapshot: CachedDomSnapshot,
    },
    /// CEF evaluation failed or timed out — fall back cleanly (e.g. AX tree).
    Fallback {
        request: PendingDomSnapshotRequest,
        error: String,
    },
}

/// Strip `#fragment` from a URL so intra-document anchor scrolls do not invalidate snapshots.
#[must_use]
pub fn strip_url_fragment(url: &str) -> &str {
    let trimmed = url.trim();
    trimmed.split('#').next().unwrap_or(trimmed)
}

/// Pure-Rust manager for per-view live DOM snapshot caching and stale-response rejection.
#[derive(Debug, Default)]
pub struct ReaderSnapshotManager {
    next_request_id: u64,
    view_generations: BTreeMap<ViewId, u64>,
    cache: BTreeMap<ViewId, CachedDomSnapshot>,
    cache_order: VecDeque<ViewId>,
    pending: BTreeMap<u64, PendingDomSnapshotRequest>,
}

impl ReaderSnapshotManager {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up a cached live DOM snapshot matching `(view_id, current_url)` (ignoring `#fragment`).
    pub fn lookup_cached(
        &mut self,
        view_id: ViewId,
        current_url: &str,
    ) -> Option<CachedDomSnapshot> {
        let needle = strip_url_fragment(current_url);
        let matches = self
            .cache
            .get(&view_id)
            .is_some_and(|snap| strip_url_fragment(&snap.url) == needle);
        if !matches {
            return None;
        }
        if let Some(pos) = self.cache_order.iter().position(|&v| v == view_id) {
            self.cache_order.remove(pos);
        }
        self.cache_order.push_back(view_id);
        self.cache.get(&view_id).cloned()
    }

    /// Store a validated live DOM snapshot in the bounded LRU cache.
    pub fn store_cached(&mut self, view_id: ViewId, snapshot: CachedDomSnapshot) {
        if let Some(pos) = self.cache_order.iter().position(|&v| v == view_id) {
            self.cache_order.remove(pos);
        }
        while self.cache.len() >= MAX_CACHED_DOM_SNAPSHOTS {
            if let Some(oldest) = self.cache_order.pop_front() {
                self.cache.remove(&oldest);
            } else {
                self.cache.clear();
                break;
            }
        }
        self.cache_order.push_back(view_id);
        self.cache.insert(view_id, snapshot);
    }

    /// Register a new in-flight `ExtractDomSnapshot` request, superseding older
    /// requests with the same `(view_id, intent_kind)` so rapid toggles never race.
    pub fn begin_request(
        &mut self,
        view_id: ViewId,
        expected_url: String,
        intent: PendingSnapshotIntent,
    ) -> u64 {
        let intent_discriminant = std::mem::discriminant(&intent);
        self.pending.retain(|_, existing| {
            !(existing.view_id == view_id
                && std::mem::discriminant(&existing.intent) == intent_discriminant)
        });
        self.next_request_id = self.next_request_id.saturating_add(1).max(1);
        let request_id = self.next_request_id;
        let generation = *self.view_generations.get(&view_id).unwrap_or(&0);
        self.pending.insert(
            request_id,
            PendingDomSnapshotRequest {
                request_id,
                view_id,
                expected_url,
                generation,
                intent,
            },
        );
        request_id
    }

    /// Cancel any pending `EnterReader` request for `tab_id` (e.g. if user exits Reader early).
    pub fn cancel_reader_for_tab(&mut self, tab_id: TabId) {
        self.pending.retain(|_, req| {
            !matches!(
                req.intent,
                PendingSnapshotIntent::Automatic { tab_id: t }
                | PendingSnapshotIntent::EnterReader { tab_id: t, .. } if t == tab_id
            )
        });
    }

    /// Invalidate cached snapshots and bump generation for `view_id` on navigation/reload.
    pub fn invalidate_view(&mut self, view_id: ViewId) {
        self.cache.remove(&view_id);
        if let Some(pos) = self.cache_order.iter().position(|&v| v == view_id) {
            self.cache_order.remove(pos);
        }
        let generation = self.view_generations.entry(view_id).or_insert(0);
        *generation = generation.saturating_add(1);
        self.pending.retain(|_, req| req.view_id != view_id);
    }

    /// Remove all cached and pending state when a view is destroyed.
    pub fn remove_view(&mut self, view_id: ViewId) {
        self.invalidate_view(view_id);
        self.view_generations.remove(&view_id);
    }

    /// Expire a specific `request_id` if it is still pending (safety timeout fallback).
    pub fn expire_request(&mut self, request_id: u64) -> Option<PendingDomSnapshotRequest> {
        self.pending.remove(&request_id)
    }

    /// Match an incoming `DomSnapshotReady` event against pending requests and
    /// active view generation/URL, caching valid snapshots automatically.
    #[allow(clippy::too_many_arguments)]
    pub fn accept_response(
        &mut self,
        view_id: ViewId,
        request_id: u64,
        current_tab_url: Option<&str>,
        snapshot_url: String,
        title: String,
        html: String,
        selection_html: Option<String>,
        truncated: bool,
        error: Option<String>,
    ) -> SnapshotResolution {
        let Some(request) = self.pending.remove(&request_id) else {
            return SnapshotResolution::Stale;
        };
        if request.view_id != view_id {
            return SnapshotResolution::Stale;
        }
        let current_gen = *self.view_generations.get(&view_id).unwrap_or(&0);
        if current_gen != request.generation {
            return SnapshotResolution::Stale;
        }
        if let Some(cur_url) = current_tab_url
            && !cur_url.trim().is_empty()
            && !request.expected_url.trim().is_empty()
            && strip_url_fragment(cur_url) != strip_url_fragment(&request.expected_url)
        {
            return SnapshotResolution::Stale;
        }
        if let Some(err) = error {
            return SnapshotResolution::Fallback {
                request,
                error: err,
            };
        }
        if matches!(request.intent, PendingSnapshotIntent::Automatic { .. })
            && !snapshot_url.is_empty()
            && strip_url_fragment(&snapshot_url) != strip_url_fragment(&request.expected_url)
        {
            return SnapshotResolution::Stale;
        }
        if html.trim().is_empty() {
            return SnapshotResolution::Fallback {
                request,
                error: "empty live DOM snapshot".to_owned(),
            };
        }

        let resolved_url = if snapshot_url.trim().is_empty() {
            request.expected_url.clone()
        } else {
            snapshot_url
        };
        let snapshot = CachedDomSnapshot {
            url: resolved_url,
            title,
            html,
            selection_html: selection_html.filter(|s| !s.trim().is_empty()),
            truncated,
        };
        self.store_cached(view_id, snapshot.clone());
        SnapshotResolution::Ready { request, snapshot }
    }

    #[cfg(test)]
    pub fn cached_count(&self) -> usize {
        self.cache.len()
    }
}

// ---------------------------------------------------------------------------
// Bounded Reader Mode Figure Image Cache & Local Decoders (`BWB-1578`)
// ---------------------------------------------------------------------------

/// Decoded Reader Mode figure image paired with intrinsic pixel dimensions.
#[derive(Clone, Debug)]
pub struct ReaderDecodedImage {
    pub image: Arc<Image>,
    pub width: u32,
    pub height: u32,
    pub approx_bytes: usize,
}

/// Lifecycle state for a Reader Mode figure image URL.
#[derive(Clone, Debug)]
pub enum ReaderImageEntry {
    Loading,
    Ready(ReaderDecodedImage),
    Failed(#[allow(dead_code)] String),
}

/// Bounded LRU cache of Reader Mode figure images, isolated by Private-window flag.
#[derive(Debug, Default)]
pub struct ReaderImageCache {
    entries: BTreeMap<(bool, String), ReaderImageEntry>,
    order: VecDeque<(bool, String)>,
    total_bytes: usize,
}

impl ReaderImageCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn get(&self, is_private: bool, url: &str) -> Option<&ReaderImageEntry> {
        self.entries.get(&(is_private, url.to_owned()))
    }

    pub fn mark_loading(&mut self, is_private: bool, url: String) {
        let key = (is_private, url);
        if matches!(
            self.entries.get(&key),
            Some(ReaderImageEntry::Ready(_) | ReaderImageEntry::Loading)
        ) {
            return;
        }
        self.touch_and_insert(key, ReaderImageEntry::Loading);
    }

    pub fn insert_ready(&mut self, is_private: bool, url: String, decoded: ReaderDecodedImage) {
        let key = (is_private, url);
        self.touch_and_insert(key, ReaderImageEntry::Ready(decoded));
    }

    pub fn mark_failed(&mut self, is_private: bool, url: String, reason: String) {
        let key = (is_private, url);
        self.touch_and_insert(key, ReaderImageEntry::Failed(reason));
    }

    /// Purge all cached Private-window figure images (called on Private tab close).
    pub fn clear_private(&mut self) {
        let mut removed_bytes = 0usize;
        self.entries.retain(|(priv_flag, _), entry| {
            if *priv_flag {
                if let ReaderImageEntry::Ready(img) = entry {
                    removed_bytes = removed_bytes.saturating_add(img.approx_bytes);
                }
                false
            } else {
                true
            }
        });
        self.order.retain(|(priv_flag, _)| !*priv_flag);
        self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
    }

    fn touch_and_insert(&mut self, key: (bool, String), entry: ReaderImageEntry) {
        if let Some(old) = self.entries.remove(&key)
            && let ReaderImageEntry::Ready(img) = old
        {
            self.total_bytes = self.total_bytes.saturating_sub(img.approx_bytes);
        }
        if let Some(pos) = self.order.iter().position(|k| k == &key) {
            self.order.remove(pos);
        }
        let added_bytes = match &entry {
            ReaderImageEntry::Ready(img) => img.approx_bytes,
            _ => 0,
        };
        while self.entries.len() >= MAX_READER_IMAGE_CACHE_ENTRIES
            || (self.total_bytes.saturating_add(added_bytes) > MAX_READER_IMAGE_CACHE_TOTAL_BYTES
                && !self.entries.is_empty())
        {
            if let Some(oldest) = self.order.pop_front() {
                if let Some(ReaderImageEntry::Ready(evicted)) = self.entries.remove(&oldest) {
                    self.total_bytes = self.total_bytes.saturating_sub(evicted.approx_bytes);
                }
            } else {
                self.entries.clear();
                self.total_bytes = 0;
                break;
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(added_bytes);
        self.order.push_back(key.clone());
        self.entries.insert(key, entry);
    }

    #[cfg(test)]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

/// Decode raw image bytes (PNG, JPEG, WebP, GIF, BMP, ICO, or SVG) into a bounded
/// GPUI [`Image`] paired with intrinsic pixel dimensions.
#[must_use]
pub fn decode_reader_image_bytes(
    mime_type: &str,
    bytes: &[u8],
    hinted_dims: Option<(u32, u32)>,
) -> Option<ReaderDecodedImage> {
    if bytes.is_empty() || bytes.len() > MAX_READER_IMAGE_BYTES {
        return None;
    }
    let format = detect_image_format(mime_type, bytes)?;
    let (width, height) = hinted_dims
        .filter(|&(w, h)| w > 0 && h > 0)
        .or_else(|| probe_image_dimensions(format, bytes))
        .unwrap_or((640, 360));
    Some(ReaderDecodedImage {
        image: Arc::new(Image::from_bytes(format, bytes.to_vec())),
        width,
        height,
        approx_bytes: bytes.len(),
    })
}

/// Decode a safe `data:image/...` URI (`base64` or UTF-8 SVG) into a bounded GPUI image.
#[must_use]
pub fn decode_data_image_uri(uri: &str) -> Option<ReaderDecodedImage> {
    let rest = uri.trim().strip_prefix("data:")?;
    let (header, payload) = rest.split_once(',')?;
    let header_lower = header.to_ascii_lowercase();
    let mime = header_lower.split(';').next().unwrap_or("").trim();
    if !matches!(
        mime,
        "image/png"
            | "image/jpeg"
            | "image/jpg"
            | "image/webp"
            | "image/gif"
            | "image/bmp"
            | "image/svg+xml"
    ) {
        return None;
    }
    let is_base64 = header_lower
        .split(';')
        .skip(1)
        .any(|part| part.trim() == "base64");
    let bytes = if is_base64 {
        base64_decode(payload, MAX_READER_IMAGE_BYTES)?
    } else if mime == "image/svg+xml" {
        let decoded = percent_decode_bytes(payload, MAX_READER_IMAGE_BYTES)?;
        if decoded.len() > MAX_READER_IMAGE_BYTES {
            return None;
        }
        decoded
    } else {
        return None;
    };
    decode_reader_image_bytes(mime, &bytes, None)
}

/// Resolve an embedded local fixture illustration (`omasium-inline://journal/figure-0.svg`).
#[must_use]
pub fn resolve_local_fixture_figure_image(src: &str) -> Option<ReaderDecodedImage> {
    if src == JOURNAL_INLINE_FIGURE_URI {
        let html = embedded_fixture_html(&Route::Journal)?;
        let (svg_bytes, width, height) = extract_journal_inline_svg(html)?;
        return decode_reader_image_bytes("image/svg+xml", &svg_bytes, Some((width, height)));
    }
    None
}

fn extract_journal_inline_svg(html: &str) -> Option<(Vec<u8>, u32, u32)> {
    let start = html.find("<svg")?;
    let end_rel = html[start..].find("</svg>")?;
    let raw_svg = &html[start..start + end_rel + "</svg>".len()];
    let (w, h) = parse_svg_viewbox_dims(raw_svg).unwrap_or((800, 254));
    let standalone = if raw_svg.contains("xmlns=") {
        raw_svg.to_owned()
    } else {
        raw_svg.replacen(
            "<svg",
            &format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}""#),
            1,
        )
    };
    Some((standalone.into_bytes(), w, h))
}

fn extract_journal_figure_metadata(html: &str) -> Option<(String, Option<String>)> {
    let fig_start = html.find("<figure>")?;
    let fig_end = html[fig_start..].find("</figure>")?;
    let fig = &html[fig_start..fig_start + fig_end];
    let alt = extract_html_attr(fig, "aria-label")
        .unwrap_or_else(|| "Scheldt river landscape illustration".to_owned());
    let caption = fig.find("<figcaption>").and_then(|c_start| {
        let body = &fig[c_start + "<figcaption>".len()..];
        let c_end = body.find("</figcaption>")?;
        let text = body[..c_end]
            .replace("&nbsp;", " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        (!text.is_empty()).then_some(text)
    });
    Some((alt, caption))
}

fn extract_html_attr(fragment: &str, attr_name: &str) -> Option<String> {
    let needle = format!("{attr_name}=\"");
    let start = fragment.find(&needle)? + needle.len();
    let end = fragment[start..].find('"')?;
    Some(fragment[start..start + end].trim().to_owned())
}

fn percent_decode_bytes(input: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len().min(max_bytes));
    let mut i = 0;
    while i < bytes.len() {
        if out.len() >= max_bytes {
            return None;
        }
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn probe_image_dimensions(format: ImageFormat, bytes: &[u8]) -> Option<(u32, u32)> {
    match format {
        ImageFormat::Png if bytes.len() >= 24 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" => {
            let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
            let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            (w > 0 && h > 0).then_some((w, h))
        }
        ImageFormat::Gif if bytes.len() >= 10 && bytes.starts_with(b"GIF8") => {
            let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
            let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
            (w > 0 && h > 0).then_some((w, h))
        }
        ImageFormat::Jpeg => probe_jpeg_dimensions(bytes),
        ImageFormat::Webp => probe_webp_dimensions(bytes),
        ImageFormat::Svg => std::str::from_utf8(bytes)
            .ok()
            .and_then(parse_svg_viewbox_dims),
        _ => None,
    }
}

fn probe_jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xff || bytes[1] != 0xd8 {
        return None;
    }
    let mut i = 2usize;
    while i + 4 < bytes.len() {
        if bytes[i] != 0xff {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xff {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if matches!(marker, 0xd8 | 0xd9 | 0x01) {
            continue;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = usize::from(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        if matches!(marker, 0xc0..=0xc2) && seg_len >= 7 {
            let h = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
            let w = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
            return (w > 0 && h > 0).then_some((w, h));
        }
        i += seg_len;
    }
    None
}

fn probe_webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 30 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    match &bytes[12..16] {
        b"VP8X" if bytes.len() >= 30 => {
            let w = 1
                + (u32::from(bytes[24])
                    | (u32::from(bytes[25]) << 8)
                    | (u32::from(bytes[26]) << 16));
            let h = 1
                + (u32::from(bytes[27])
                    | (u32::from(bytes[28]) << 8)
                    | (u32::from(bytes[29]) << 16));
            Some((w, h))
        }
        b"VP8 " if bytes.len() >= 30 => {
            let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff);
            let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff);
            (w > 0 && h > 0).then_some((w, h))
        }
        b"VP8L" if bytes.len() >= 25 => {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = (bits & 0x3fff) + 1;
            let h = ((bits >> 14) & 0x3fff) + 1;
            Some((w, h))
        }
        _ => None,
    }
}

fn parse_svg_viewbox_dims(svg_text: &str) -> Option<(u32, u32)> {
    let vb = extract_html_attr(svg_text, "viewBox")
        .or_else(|| extract_html_attr(svg_text, "viewbox"))?;
    let nums: Vec<f32> = vb
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<f32>().ok())
        .collect();
    if nums.len() == 4 && nums[2] > 0.0 && nums[3] > 0.0 {
        return Some((nums[2].round() as u32, nums[3].round() as u32));
    }
    None
}

/// Compute clamped Reader Mode figure display dimensions preserving exact aspect ratio.
#[must_use]
pub fn compute_figure_display_size(
    intrinsic_w: u32,
    intrinsic_h: u32,
    column_max_w: f32,
    is_svg: bool,
) -> (f32, f32) {
    let iw = (intrinsic_w.max(1)) as f32;
    let ih = (intrinsic_h.max(1)) as f32;
    let max_w = column_max_w.max(160.0);
    let max_h = READER_FIGURE_MAX_HEIGHT_PX;
    let scale = if is_svg {
        (max_w / iw).min(max_h / ih)
    } else {
        (max_w / iw).min(max_h / ih).min(1.0)
    };
    let w = (iw * scale).round().max(24.0);
    let h = (ih * scale).round().max(24.0);
    (w, h)
}

/// Walk a [`DocumentAst`] and return deduplicated `Block::Figure` image URLs
/// (capped at [`MAX_READER_FIGURES_PER_ARTICLE`]).
#[must_use]
pub fn collect_figure_urls(doc: &DocumentAst) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    fn visit(
        blocks: &[Block],
        seen: &mut std::collections::BTreeSet<String>,
        out: &mut Vec<String>,
    ) {
        for block in blocks {
            if out.len() >= MAX_READER_FIGURES_PER_ARTICLE {
                return;
            }
            match block {
                Block::Figure { src, .. } => {
                    let trimmed = src.trim();
                    if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
                        out.push(trimmed.to_owned());
                    }
                }
                Block::BlockQuote(inner) | Block::Alert { blocks: inner, .. } => {
                    visit(inner, seen, out);
                }
                Block::List { items, .. } => {
                    for item in items {
                        visit(&item.blocks, seen, out);
                    }
                }
                Block::DefinitionList(items) => {
                    for item in items {
                        for def in &item.definitions {
                            visit(def, seen, out);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    visit(&doc.blocks, &mut seen, &mut urls);
    for fn_def in &doc.footnotes {
        visit(&fn_def.blocks, &mut seen, &mut urls);
    }
    urls
}

/// Active view mode inside Native GPUI Reader Mode (`docs/reader.md` §3 & §6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReaderViewMode {
    #[default]
    Rendered,
    RawMarkdown,
}

/// Backing content source for a tab in Native GPUI Reader Mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReaderSource {
    /// Compiled local `omasium://` fixture HTML (`journal`, `draft`, `geometry`, `controls`).
    LocalFixture(Route),
    /// HTML snapshot captured from a live CEF tab (post-JS DOM + `getComputedStyle`, or AX fallback).
    LiveHtml {
        url: String,
        title: String,
        html: String,
        selection_html: Option<String>,
    },
    /// Plain-text local `.md` file from the Reading List (opens with 0 Chromium renderers!).
    OfflineReadingFile {
        path: PathBuf,
        url: String,
        raw_markdown: String,
    },
}

/// Per-tab Native GPUI Reader Mode state.
#[derive(Clone, Debug)]
pub struct ReaderTabState {
    pub view_mode: ReaderViewMode,
    pub extract_mode: ExtractMode,
    pub source: ReaderSource,
    pub result: ExtractResult,
    pub font_size: f32,
    pub measure_ch: u32,
    pub font_family: ReaderFontFamily,
    pub font_overridden: bool,
    /// Currently selected/focused heading index synced with `About` Reader Outline TOC.
    pub selected_heading: Option<usize>,
    /// Currently selected/highlighted footnote ID jumped to from inline `[1]` / `#cite_note-*`.
    pub selected_footnote: Option<String>,
    /// True while awaiting an in-flight `HostCommand::ExtractDomSnapshot` from CEF (< 30 ms).
    pub loading: bool,
    /// Pending `ExtractDomSnapshot` request ID while `loading` is true.
    pub pending_request_id: Option<u64>,
    /// True if the live DOM snapshot hit the 4 MiB truncation guard.
    pub snapshot_truncated: bool,
    /// True when this Reader tab belongs to a Private window.
    pub is_private: bool,
    /// True when the tab's backing Chromium CEF view is hidden (`WasHidden(true)`).
    pub cef_hidden: bool,
    pub(crate) scroll_handle: ScrollHandle,
    last_scrolled_heading: Cell<Option<usize>>,
    last_scrolled_footnote: RefCell<Option<String>>,
}

impl ReaderTabState {
    /// Build a Reader state from `source` using `config` typography and mode defaults.
    #[must_use]
    pub fn from_source(source: ReaderSource, config: &ReaderConfig, cef_hidden: bool) -> Self {
        let extract_mode = match config.default_mode {
            ReaderDefaultMode::Article => ExtractMode::Article,
            ReaderDefaultMode::Full => ExtractMode::Full,
        };
        let result = extract_from_source(&source, extract_mode, config);
        Self {
            view_mode: ReaderViewMode::Rendered,
            extract_mode,
            source,
            result,
            font_size: (config.font_size as f32).clamp(READER_MIN_FONT_SIZE, READER_MAX_FONT_SIZE),
            measure_ch: parse_measure_ch(&config.measure),
            font_family: config.font_family,
            font_overridden: false,
            selected_heading: None,
            selected_footnote: None,
            loading: false,
            pending_request_id: None,
            snapshot_truncated: false,
            is_private: false,
            cef_hidden,
            scroll_handle: ScrollHandle::new(),
            last_scrolled_heading: Cell::new(None),
            last_scrolled_footnote: RefCell::new(None),
        }
    }

    /// Build a crisp non-jarring loading state while awaiting `DomSnapshotReady` from CEF.
    #[must_use]
    pub fn loading_live(
        url: String,
        title: String,
        target_view_mode: ReaderViewMode,
        config: &ReaderConfig,
        is_private: bool,
        request_id: u64,
    ) -> Self {
        let extract_mode = match config.default_mode {
            ReaderDefaultMode::Article => ExtractMode::Article,
            ReaderDefaultMode::Full => ExtractMode::Full,
        };
        let placeholder = fallback_extract_result(&title, &url, extract_mode, "");
        Self {
            view_mode: target_view_mode,
            extract_mode,
            source: ReaderSource::LiveHtml {
                url,
                title,
                html: String::new(),
                selection_html: None,
            },
            result: placeholder,
            font_size: (config.font_size as f32).clamp(READER_MIN_FONT_SIZE, READER_MAX_FONT_SIZE),
            measure_ch: parse_measure_ch(&config.measure),
            font_family: config.font_family,
            font_overridden: false,
            selected_heading: None,
            selected_footnote: None,
            loading: true,
            pending_request_id: Some(request_id),
            snapshot_truncated: false,
            is_private,
            cef_hidden: false,
            scroll_handle: ScrollHandle::new(),
            last_scrolled_heading: Cell::new(None),
            last_scrolled_footnote: RefCell::new(None),
        }
    }

    /// Populate this tab from a completed live DOM snapshot (or fallback HTML).
    pub fn apply_live_snapshot(
        &mut self,
        snapshot: CachedDomSnapshot,
        config: &ReaderConfig,
        cef_hidden: bool,
    ) {
        self.source = ReaderSource::LiveHtml {
            url: snapshot.url,
            title: snapshot.title,
            html: snapshot.html,
            selection_html: snapshot.selection_html,
        };
        if self.extract_mode == ExtractMode::Selection && !self.has_selection() {
            self.extract_mode = ExtractMode::Article;
        }
        self.result = extract_from_source(&self.source, self.extract_mode, config);
        self.loading = false;
        self.pending_request_id = None;
        self.snapshot_truncated = snapshot.truncated;
        self.cef_hidden = cef_hidden;
        self.selected_heading = None;
        self.selected_footnote = None;
        self.last_scrolled_heading.set(None);
        *self.last_scrolled_footnote.borrow_mut() = None;
        self.scroll_handle.set_offset(point(px(0.), px(0.)));
    }

    /// True when the backing live DOM snapshot captured a non-empty user selection.
    #[must_use]
    pub fn has_selection(&self) -> bool {
        matches!(
            &self.source,
            ReaderSource::LiveHtml {
                selection_html: Some(sel),
                ..
            } if !sel.trim().is_empty()
        )
    }

    /// Re-extract the current source when switching between `Article`, `Full`, and `Selection` modes.
    pub fn set_extract_mode(&mut self, mode: ExtractMode, config: &ReaderConfig) {
        if self.extract_mode == mode {
            return;
        }
        if mode == ExtractMode::Selection && !self.has_selection() {
            return;
        }
        self.extract_mode = mode;
        if !self.loading {
            self.result = extract_from_source(&self.source, mode, config);
        }
        self.selected_heading = None;
        self.selected_footnote = None;
        self.last_scrolled_heading.set(None);
        *self.last_scrolled_footnote.borrow_mut() = None;
        self.scroll_handle.set_offset(point(px(0.), px(0.)));
    }

    /// Toggle cleanly between Rendered AST view and Raw Markdown view (`Ctrl+Alt+M`).
    pub fn toggle_view_mode(&mut self) -> ReaderViewMode {
        self.view_mode = match self.view_mode {
            ReaderViewMode::Rendered => ReaderViewMode::RawMarkdown,
            ReaderViewMode::RawMarkdown => ReaderViewMode::Rendered,
        };
        self.last_scrolled_heading.set(None);
        *self.last_scrolled_footnote.borrow_mut() = None;
        self.scroll_handle.set_offset(point(px(0.), px(0.)));
        self.view_mode
    }

    /// Adjust Reader typography size (`[` / `]`), clamped to `12..=28 px`.
    pub fn adjust_font_size(&mut self, delta: f32) -> f32 {
        self.font_size = (self.font_size + delta).clamp(READER_MIN_FONT_SIZE, READER_MAX_FONT_SIZE);
        self.font_size
    }

    /// Cycle the typeface for this Reader session.
    pub fn toggle_font_family(&mut self) {
        self.font_overridden = true;
        self.font_family = self.font_family.next();
    }

    /// Select a heading from the Outline TOC and force scrolling to it on next render.
    pub fn select_heading(&mut self, heading_idx: usize) {
        self.selected_heading = Some(heading_idx);
        self.selected_footnote = None;
        self.view_mode = ReaderViewMode::Rendered;
        self.last_scrolled_heading.set(None);
    }

    /// Select a footnote definition from an inline `[1]` citation / `#cite_note-*` jump.
    pub fn select_footnote(&mut self, footnote_id: String) {
        self.selected_footnote = Some(footnote_id);
        self.view_mode = ReaderViewMode::Rendered;
        *self.last_scrolled_footnote.borrow_mut() = None;
    }

    /// Formatted Markdown payload honoring `reader.copy_format` for `Ctrl+Shift+M`.
    #[must_use]
    pub fn markdown_for_copy(&self, copy_format: ReaderCopyFormat) -> String {
        format_copy_markdown(&self.result.document, copy_format)
    }

    /// True if this Reader view was opened from an offline Reading List `.md` file
    /// with zero backing Chromium renderers.
    #[must_use]
    pub const fn is_offline_file(&self) -> bool {
        matches!(self.source, ReaderSource::OfflineReadingFile { .. })
    }
}

/// Return the embedded fixture HTML for compiled local `omasium://` routes.
#[must_use]
pub fn embedded_fixture_html(route: &Route) -> Option<&'static str> {
    match route {
        Route::Journal => Some(include_str!("../../../../fixtures/journal.html")),
        Route::Draft => Some(include_str!("../../../../fixtures/draft.html")),
        Route::Geometry => Some(include_str!("../../../../fixtures/geometry.html")),
        Route::Controls => Some(include_str!("../../../../fixtures/controls.html")),
        Route::Web(_) => None,
    }
}

/// Parse `"68ch"` -> `68` (clamped `56..=84`, default `68`).
#[must_use]
pub fn parse_measure_ch(measure: &str) -> u32 {
    measure
        .trim()
        .strip_suffix("ch")
        .and_then(|n| n.parse::<u32>().ok())
        .map(|n| n.clamp(56, 84))
        .unwrap_or(68)
}

/// Format a [`DocumentAst`] into GFM Markdown honoring `reader.copy_format`.
#[must_use]
pub fn format_copy_markdown(doc: &DocumentAst, copy_format: ReaderCopyFormat) -> String {
    let header = match copy_format {
        ReaderCopyFormat::SourceHeader => HeaderFormat::SourceHeader,
        ReaderCopyFormat::Frontmatter => HeaderFormat::Frontmatter,
        ReaderCopyFormat::Body => HeaderFormat::None,
    };
    emit_markdown(doc, header)
}

/// Synthesize clean semantic HTML from a live tab's accessibility tree (`A11yDocumentState`)
/// so arbitrary live web pages extract cleanly through `omasium-extract`.
#[must_use]
pub fn html_from_a11y_tree(title: &str, url: &str, a11y: &A11yDocumentState) -> String {
    let escaped_title = escape_html(if title.trim().is_empty() { url } else { title });
    let mut body = String::new();
    let mut emitted_nodes = 0usize;

    if let Some(main_id) = a11y.main_tree_id()
        && let Some(tree) = a11y.trees().get(main_id)
        && let Some(root_id) = tree.root_id
    {
        let mut visited = std::collections::BTreeSet::new();
        let mut stack = vec![root_id];
        while let Some(node_id) = stack.pop() {
            if !visited.insert(node_id) {
                continue;
            }
            let Some(node) = tree.nodes.get(&node_id) else {
                continue;
            };
            if node.ignored {
                for &child in node.child_ids.iter().rev() {
                    stack.push(child);
                }
                continue;
            }
            let name = node.name.as_deref().unwrap_or("").trim();
            match &node.role {
                A11yRole::Heading => {
                    if !name.is_empty() {
                        body.push_str("<h2>");
                        body.push_str(&escape_html(name));
                        body.push_str("</h2>\n");
                        emitted_nodes += 1;
                        continue;
                    }
                }
                A11yRole::Paragraph => {
                    let text = collect_a11y_subtree_text(tree, node_id);
                    if !text.is_empty() {
                        body.push_str("<p>");
                        body.push_str(&escape_html(&text));
                        body.push_str("</p>\n");
                        emitted_nodes += 1;
                        continue;
                    }
                }
                A11yRole::Link => {
                    if !name.is_empty() {
                        body.push_str("<p><a href=\"");
                        body.push_str(&escape_html(url));
                        body.push_str("\">");
                        body.push_str(&escape_html(name));
                        body.push_str("</a></p>\n");
                        emitted_nodes += 1;
                        continue;
                    }
                }
                A11yRole::StaticText if !name.is_empty() && name.len() > 2 => {
                    body.push_str("<p>");
                    body.push_str(&escape_html(name));
                    body.push_str("</p>\n");
                    emitted_nodes += 1;
                    continue;
                }
                _ => {}
            }
            for &child in node.child_ids.iter().rev() {
                stack.push(child);
            }
        }
    }

    if emitted_nodes == 0 {
        return String::new();
    }

    format!(
        "<!doctype html><html><head><title>{escaped_title}</title></head><body><article><h1>{escaped_title}</h1>\n{body}</article></body></html>"
    )
}

fn collect_a11y_subtree_text(
    tree: &omasium::accessibility::A11yFrameTree,
    start_id: i32,
) -> String {
    let mut parts = Vec::new();
    let mut visited = std::collections::BTreeSet::new();
    let mut stack = vec![start_id];
    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        let Some(node) = tree.nodes.get(&id) else {
            continue;
        };
        if let Some(name) = node.name.as_deref().map(str::trim)
            && !name.is_empty()
            && (node.child_ids.is_empty() || matches!(node.role, A11yRole::StaticText))
        {
            parts.push(name.to_owned());
            continue;
        }
        for &child in node.child_ids.iter().rev() {
            stack.push(child);
        }
    }
    parts.join(" ")
}

/// Extract a [`ReaderSource`] into an [`ExtractResult`].
#[must_use]
pub fn extract_from_source(
    source: &ReaderSource,
    mode: ExtractMode,
    config: &ReaderConfig,
) -> ExtractResult {
    match source {
        ReaderSource::LocalFixture(route) => {
            let html = embedded_fixture_html(route).unwrap_or("");
            let effective_mode = if mode == ExtractMode::Selection {
                ExtractMode::Article
            } else {
                mode
            };
            let opts = ExtractOptions {
                mode: effective_mode,
                base_url: Some(route.url().to_owned()),
                header: HeaderFormat::None,
                strip_tracking_params: config.strip_tracking_params,
                ..Default::default()
            };
            let mut res = extract_html(html, &opts).unwrap_or_else(|_| {
                fallback_extract_result(
                    route.url(),
                    route.url(),
                    effective_mode,
                    "Failed to extract fixture",
                )
            });
            if matches!(route, Route::Journal)
                && let Some((alt, caption_text)) = extract_journal_figure_metadata(html)
            {
                let caption_inlines = caption_text.as_ref().map(|c| vec![Inline::Text(c.clone())]);
                let figure_block = Block::Figure {
                    src: JOURNAL_INLINE_FIGURE_URI.to_owned(),
                    alt,
                    title: None,
                    caption: caption_inlines,
                };
                if let Some(cap_str) = caption_text.as_deref()
                    && let Some(pos) = res.document.blocks.iter().position(|b| {
                        matches!(b, Block::Paragraph(inlines) if inlines_to_plain_text(inlines).trim() == cap_str)
                    })
                {
                    res.document.blocks[pos] = figure_block;
                } else {
                    let insert_at = res
                        .document
                        .blocks
                        .iter()
                        .position(|b| matches!(b, Block::Heading { level: 1, .. }))
                        .map(|h1| (h1 + 2).min(res.document.blocks.len()))
                        .unwrap_or(0);
                    res.document.blocks.insert(insert_at, figure_block);
                }
                res.markdown = emit_markdown(&res.document, HeaderFormat::None);
            }
            res
        }
        ReaderSource::LiveHtml {
            url,
            title,
            html,
            selection_html,
        } => {
            let base = if url.starts_with("http://") || url.starts_with("https://") {
                Some(url.clone())
            } else {
                None
            };
            let (effective_mode, effective_html) = if mode == ExtractMode::Selection {
                if let Some(sel) = selection_html.as_deref().filter(|s| !s.trim().is_empty()) {
                    (ExtractMode::Selection, sel)
                } else {
                    (ExtractMode::Article, html.as_str())
                }
            } else {
                (mode, html.as_str())
            };
            let opts = ExtractOptions {
                mode: effective_mode,
                base_url: base,
                header: HeaderFormat::None,
                strip_tracking_params: config.strip_tracking_params,
                ..Default::default()
            };
            let mut res = extract_html(effective_html, &opts).unwrap_or_else(|_| {
                fallback_extract_result(title, url, effective_mode, effective_html)
            });
            if res.document.metadata.title.is_none() && !title.trim().is_empty() {
                res.document.metadata.title = Some(title.clone());
            }
            if res.document.metadata.url.is_none() && !url.trim().is_empty() {
                res.document.metadata.url = Some(url.clone());
            }
            res
        }
        ReaderSource::OfflineReadingFile {
            path,
            url,
            raw_markdown,
        } => {
            let fallback_title = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Reading List Article");
            parse_markdown_to_extract_result(raw_markdown, fallback_title, Some(url.as_str()))
        }
    }
}

fn fallback_extract_result(
    title: &str,
    url: &str,
    mode: ExtractMode,
    body_text: &str,
) -> ExtractResult {
    let doc = DocumentAst {
        metadata: DocumentMetadata {
            title: Some(title.to_owned()),
            url: Some(url.to_owned()),
            canonical_url: Some(canonical_url(url)),
            site: Some(host_from_url(url)),
            word_count: body_text.split_whitespace().count(),
            reading_time_min: 1,
            adapter: AdapterKind::Generic,
            mode,
            ..Default::default()
        },
        blocks: vec![Block::Paragraph(vec![Inline::Text(body_text.to_owned())])],
        footnotes: Vec::new(),
    };
    let markdown = emit_markdown(&doc, HeaderFormat::None);
    let word_count = doc.metadata.word_count;
    ExtractResult {
        document: doc,
        markdown,
        report: ExtractionReport {
            mode,
            adapter: AdapterKind::Generic,
            confidence: Confidence::Low,
            stripped_nodes: 0,
            stripped_hidden_nodes: 0,
            sanitized_urls: 0,
            omitted_cross_origin_frames: Vec::new(),
            word_count,
            reading_time_min: 1,
            headings: Vec::new(),
        },
    }
}

/// Parse plain UTF-8 Markdown (with optional YAML frontmatter) into a typed
/// [`DocumentAst`] + [`ExtractResult`] for BOTH:
/// 1. Offline Reading List `.md` files (0 Chromium renderers!).
/// 2. Live split Markdown preview inside the Maximized `Note` tab (`Ctrl+Alt+E`).
#[must_use]
pub fn parse_markdown_to_extract_result(
    raw_markdown: &str,
    fallback_title: &str,
    fallback_url: Option<&str>,
) -> ExtractResult {
    let (mut metadata, body) = split_yaml_frontmatter(raw_markdown);
    if metadata.url.is_none()
        && let Some(u) = fallback_url
        && !u.trim().is_empty()
    {
        metadata.url = Some(u.to_owned());
        metadata.canonical_url = Some(canonical_url(u));
        let host = host_from_url(u);
        if !host.is_empty() {
            metadata.site = Some(host);
        }
    }

    let blocks = parse_markdown_blocks(body);
    let mut headings = Vec::new();
    let mut word_count = 0usize;
    for block in &blocks {
        collect_block_stats(block, &mut headings, &mut word_count);
    }
    if metadata.title.is_none() {
        metadata.title = headings
            .first()
            .map(|h| h.text.clone())
            .or_else(|| (!fallback_title.trim().is_empty()).then(|| fallback_title.to_owned()));
    }
    let reading_time_min = ((word_count as f32) / 220.0).ceil().max(1.0) as u32;
    metadata.word_count = word_count;
    metadata.reading_time_min = reading_time_min;
    metadata.adapter = AdapterKind::Article;
    metadata.mode = ExtractMode::Article;

    let document = DocumentAst {
        metadata,
        blocks,
        footnotes: Vec::new(),
    };
    let report = ExtractionReport {
        mode: ExtractMode::Article,
        adapter: AdapterKind::Article,
        confidence: Confidence::High,
        stripped_nodes: 0,
        stripped_hidden_nodes: 0,
        sanitized_urls: 0,
        omitted_cross_origin_frames: Vec::new(),
        word_count,
        reading_time_min,
        headings,
    };
    ExtractResult {
        document,
        markdown: body.to_owned(),
        report,
    }
}

/// Write an extracted article as canonical UTF-8 Markdown + YAML frontmatter
/// into `reading_dir` (`docs/reader.md` §5).
///
/// Omits profile/workspace metadata when saving from a Private window (after
/// explicit human consent).
pub fn save_article_to_reading_list_file(
    result: &ExtractResult,
    reading_dir: &Path,
    now_date: &str,
) -> Result<(PathBuf, String), String> {
    fs::create_dir_all(reading_dir)
        .map_err(|err| format!("failed to create reading-list dir: {err}"))?;
    let title = result
        .document
        .metadata
        .title
        .as_deref()
        .unwrap_or("saved-article");
    let slug = slugify_title(title);
    let filename = format!("{now_date}-{slug}.md");
    let path = reading_dir.join(filename);
    let markdown = emit_markdown(&result.document, HeaderFormat::Frontmatter);
    fs::write(&path, &markdown).map_err(|err| {
        format!(
            "failed to write reading-list file {}: {err}",
            path.display()
        )
    })?;
    Ok((path, markdown))
}

fn slugify_title(title: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in title.chars() {
        if out.len() >= 64 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "article".to_owned()
    } else {
        out
    }
}

fn split_yaml_frontmatter(raw: &str) -> (DocumentMetadata, &str) {
    let mut meta = DocumentMetadata::default();
    let Some(rest) = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
    else {
        return (meta, raw);
    };
    let Some(end_idx) = rest.find("\n---\n").or_else(|| rest.find("\n---\r\n")) else {
        return (meta, raw);
    };
    let fm = &rest[..end_idx];
    let after = &rest[end_idx + 5..];
    for line in fm.lines() {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim().trim_matches('"').trim_matches('\'').to_owned();
        if val.is_empty() {
            continue;
        }
        match key {
            "title" => meta.title = Some(val),
            "url" => meta.url = Some(val),
            "canonical_url" => meta.canonical_url = Some(val),
            "site" => meta.site = Some(val),
            "author" => meta.author = Some(val),
            "published" => meta.published = Some(val),
            "saved_at" => meta.saved_at = Some(val),
            _ => {}
        }
    }
    (meta, after.trim_start_matches(['\r', '\n']))
}

fn parse_markdown_blocks(md: &str) -> Vec<Block> {
    let lines: Vec<&str> = md.lines().collect();
    let mut i = 0usize;
    let mut blocks = Vec::new();

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block (``` or ```` or ~~~).
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let fence_char = trimmed.chars().next().unwrap();
            let fence_len = trimmed.chars().take_while(|&c| c == fence_char).count();
            let lang = trimmed[fence_len..].trim();
            let language = (!lang.is_empty()).then(|| lang.to_owned());
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() {
                let candidate = lines[i].trim();
                if candidate.chars().all(|c| c == fence_char) && candidate.len() >= fence_len {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }
            blocks.push(Block::CodeBlock {
                language,
                code: code_lines.join("\n"),
            });
            continue;
        }

        // Display math block ($$ ... $$).
        if trimmed.starts_with("$$") {
            let rest = trimmed.trim_start_matches("$$").trim();
            if let Some(inline_tex) = rest.strip_suffix("$$")
                && !inline_tex.trim().is_empty()
            {
                blocks.push(Block::MathBlock {
                    tex: inline_tex.trim().to_owned(),
                });
                i += 1;
                continue;
            }
            i += 1;
            let mut tex_lines = Vec::new();
            while i < lines.len() {
                if lines[i].trim() == "$$" {
                    i += 1;
                    break;
                }
                tex_lines.push(lines[i]);
                i += 1;
            }
            blocks.push(Block::MathBlock {
                tex: tex_lines.join("\n"),
            });
            continue;
        }

        // Thematic break (`---`, `***`, `___`).
        if (trimmed.len() >= 3)
            && (trimmed.chars().all(|c| c == '-' || c == ' ')
                && trimmed.chars().filter(|&c| c == '-').count() >= 3
                || trimmed.chars().all(|c| c == '*' || c == ' ')
                    && trimmed.chars().filter(|&c| c == '*').count() >= 3
                || trimmed.chars().all(|c| c == '_' || c == ' ')
                    && trimmed.chars().filter(|&c| c == '_').count() >= 3)
        {
            blocks.push(Block::ThematicBreak);
            i += 1;
            continue;
        }

        // ATX Heading (`#`..`######`).
        if trimmed.starts_with('#') {
            let level = trimmed.chars().take_while(|&c| c == '#').count();
            if (1..=6).contains(&level)
                && trimmed
                    .as_bytes()
                    .get(level)
                    .is_some_and(|b| b.is_ascii_whitespace())
            {
                let text = trimmed[level..].trim().trim_end_matches('#').trim();
                blocks.push(Block::Heading {
                    level: level as u8,
                    id: Some(slugify_title(text)),
                    content: parse_inline_markdown(text),
                });
                i += 1;
                continue;
            }
        }

        // Blockquote or GFM Alert (`> [!NOTE]`).
        if trimmed.starts_with('>') {
            let mut quote_lines = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                let stripped = lines[i]
                    .trim_start()
                    .strip_prefix('>')
                    .unwrap_or("")
                    .strip_prefix(' ')
                    .unwrap_or_else(|| lines[i].trim_start().strip_prefix('>').unwrap_or(""));
                quote_lines.push(stripped);
                i += 1;
            }
            if let Some(first) = quote_lines.first().copied()
                && let Some(kind) = parse_gfm_alert_tag(first.trim())
            {
                let inner_md = quote_lines[1..].join("\n");
                let inner_blocks = parse_markdown_blocks(&inner_md);
                blocks.push(Block::Alert {
                    kind,
                    blocks: inner_blocks,
                });
            } else {
                let inner_md = quote_lines.join("\n");
                blocks.push(Block::BlockQuote(parse_markdown_blocks(&inner_md)));
            }
            continue;
        }

        // GFM pipe table (`| a | b |` followed by `| --- | --- |`).
        if trimmed.contains('|')
            && i + 1 < lines.len()
            && is_markdown_table_divider(lines[i + 1].trim())
        {
            let headers = split_table_cells(trimmed)
                .into_iter()
                .map(|c| parse_inline_markdown(&c))
                .collect();
            let alignments = parse_table_alignments(lines[i + 1].trim());
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() {
                let row_line = lines[i].trim();
                if row_line.is_empty() || !row_line.contains('|') {
                    break;
                }
                rows.push(
                    split_table_cells(row_line)
                        .into_iter()
                        .map(|c| parse_inline_markdown(&c))
                        .collect(),
                );
                i += 1;
            }
            blocks.push(Block::Table {
                headers,
                alignments,
                rows,
            });
            continue;
        }

        // Unordered / Task / Ordered list.
        if let Some((ordered, start_num, _, _)) = parse_list_line(trimmed) {
            let mut items = Vec::new();
            while i < lines.len() {
                let cur = lines[i].trim();
                let Some((cur_ord, _, checked, item_text)) = parse_list_line(cur) else {
                    break;
                };
                if cur_ord != ordered {
                    break;
                }
                items.push(ListItem {
                    checked,
                    blocks: vec![Block::Paragraph(parse_inline_markdown(item_text))],
                });
                i += 1;
            }
            blocks.push(Block::List {
                ordered,
                start: start_num,
                items,
            });
            continue;
        }

        // Standalone Markdown figure (`![alt](src)` with optional italicized caption next line).
        if let Some((alt, src)) = parse_standalone_markdown_image(trimmed) {
            i += 1;
            let caption = if i < lines.len() {
                let next = lines[i].trim();
                if let Some(inner) = next
                    .strip_prefix('*')
                    .and_then(|s| s.strip_suffix('*'))
                    .filter(|s| !s.is_empty() && !s.starts_with('*'))
                {
                    i += 1;
                    Some(parse_inline_markdown(inner))
                } else {
                    None
                }
            } else {
                None
            };
            blocks.push(Block::Figure {
                src,
                alt,
                title: None,
                caption,
            });
            continue;
        }

        // Paragraph (accumulates contiguous non-block lines).
        let mut para_lines = Vec::new();
        while i < lines.len() {
            let cur = lines[i].trim();
            if cur.is_empty()
                || cur.starts_with('#')
                || cur.starts_with("```")
                || cur.starts_with("~~~")
                || cur.starts_with('>')
                || cur.starts_with("$$")
                || parse_list_line(cur).is_some()
            {
                break;
            }
            para_lines.push(cur);
            i += 1;
        }
        if !para_lines.is_empty() {
            blocks.push(Block::Paragraph(parse_inline_markdown(
                &para_lines.join(" "),
            )));
        }
    }

    blocks
}

fn parse_standalone_markdown_image(trimmed: &str) -> Option<(String, String)> {
    let rest = trimmed.strip_prefix("![")?;
    let close_bracket = rest.find("](")?;
    let after_open = &rest[close_bracket + 2..];
    let close_paren = after_open.find(')')?;
    if close_paren + 1 != after_open.len() {
        return None;
    }
    let alt = rest[..close_bracket].trim().to_owned();
    let src = after_open[..close_paren].trim().to_owned();
    (!src.is_empty()).then_some((alt, src))
}

fn parse_gfm_alert_tag(line: &str) -> Option<AlertKind> {
    match line {
        "[!NOTE]" => Some(AlertKind::Note),
        "[!TIP]" => Some(AlertKind::Tip),
        "[!IMPORTANT]" => Some(AlertKind::Important),
        "[!WARNING]" => Some(AlertKind::Warning),
        "[!CAUTION]" => Some(AlertKind::Caution),
        _ => None,
    }
}

fn parse_list_line(trimmed: &str) -> Option<(bool, u64, Option<bool>, &str)> {
    for bullet in ["- ", "* ", "+ "] {
        if let Some(rest) = trimmed.strip_prefix(bullet) {
            if let Some(task) = rest
                .strip_prefix("[x] ")
                .or_else(|| rest.strip_prefix("[X] "))
            {
                return Some((false, 1, Some(true), task));
            }
            if let Some(task) = rest.strip_prefix("[ ] ") {
                return Some((false, 1, Some(false), task));
            }
            return Some((false, 1, None, rest));
        }
    }
    let digits_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len > 0
        && let Some(after_digits) = trimmed.get(digits_len..)
        && let Some(rest) = after_digits.strip_prefix(". ")
        && let Ok(num) = trimmed[..digits_len].parse::<u64>()
    {
        return Some((true, num, None, rest));
    }
    None
}

fn is_markdown_table_divider(line: &str) -> bool {
    if !line.contains('-') {
        return false;
    }
    let cells = split_table_cells(line);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let t = c.trim();
            !t.is_empty() && t.chars().all(|ch| matches!(ch, '-' | ':'))
        })
}

fn split_table_cells(line: &str) -> Vec<String> {
    let trimmed = line.trim().trim_start_matches('|').trim_end_matches('|');
    trimmed
        .split('|')
        .map(|cell| cell.trim().to_owned())
        .collect()
}

fn parse_table_alignments(line: &str) -> Vec<TableAlign> {
    split_table_cells(line)
        .into_iter()
        .map(|cell| {
            let left = cell.starts_with(':');
            let right = cell.ends_with(':');
            match (left, right) {
                (true, true) => TableAlign::Center,
                (true, false) => TableAlign::Left,
                (false, true) => TableAlign::Right,
                (false, false) => TableAlign::None,
            }
        })
        .collect()
}

/// Parse common inline GFM formatting (`code`, `**strong**`, `*em*`, `~~strike~~`, `[link](url)`).
#[must_use]
pub fn parse_inline_markdown(text: &str) -> Vec<Inline> {
    let mut out = Vec::new();
    let mut rest = text;
    let mut plain = String::new();

    let flush_plain = |buf: &mut String, dst: &mut Vec<Inline>| {
        if !buf.is_empty() {
            dst.push(Inline::Text(std::mem::take(buf)));
        }
    };

    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('`')
            && let Some(end) = after.find('`')
        {
            flush_plain(&mut plain, &mut out);
            out.push(Inline::Code(after[..end].to_owned()));
            rest = &after[end + 1..];
            continue;
        }
        if let Some(after) = rest.strip_prefix("**")
            && let Some(end) = after.find("**")
            && end > 0
        {
            flush_plain(&mut plain, &mut out);
            out.push(Inline::Strong(parse_inline_markdown(&after[..end])));
            rest = &after[end + 2..];
            continue;
        }
        if let Some(after) = rest.strip_prefix("~~")
            && let Some(end) = after.find("~~")
            && end > 0
        {
            flush_plain(&mut plain, &mut out);
            out.push(Inline::Strikethrough(parse_inline_markdown(&after[..end])));
            rest = &after[end + 2..];
            continue;
        }
        if let Some(after) = rest.strip_prefix('*')
            && !after.starts_with('*')
            && let Some(end) = after.find('*')
            && end > 0
        {
            flush_plain(&mut plain, &mut out);
            out.push(Inline::Emphasis(parse_inline_markdown(&after[..end])));
            rest = &after[end + 1..];
            continue;
        }
        if let Some(after) = rest.strip_prefix('[')
            && let Some(close_bracket) = after.find("](")
            && let Some(close_paren) = after[close_bracket + 2..].find(')')
        {
            let label = &after[..close_bracket];
            let href = &after[close_bracket + 2..close_bracket + 2 + close_paren];
            flush_plain(&mut plain, &mut out);
            out.push(Inline::Link {
                href: href.to_owned(),
                title: None,
                content: parse_inline_markdown(label),
            });
            rest = &after[close_bracket + 2 + close_paren + 1..];
            continue;
        }
        let ch = rest.chars().next().unwrap();
        plain.push(ch);
        rest = &rest[ch.len_utf8()..];
    }

    flush_plain(&mut plain, &mut out);
    if out.is_empty() {
        out.push(Inline::Text(String::new()));
    }
    out
}

/// Flatten typed inline AST nodes into clean readable plain text (used for headings/TOC/stats).
#[must_use]
pub fn inlines_to_plain_text(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for inline in inlines {
        match inline {
            Inline::Text(t) | Inline::Code(t) | Inline::MathInline(t) => out.push_str(t),
            Inline::Emphasis(inner)
            | Inline::Strong(inner)
            | Inline::Strikethrough(inner)
            | Inline::Link { content: inner, .. } => {
                out.push_str(&inlines_to_plain_text(inner));
            }
            Inline::Image { alt, .. } => {
                if !alt.is_empty() {
                    out.push_str(alt);
                }
            }
            Inline::FootnoteRef(id) => {
                out.push('[');
                out.push_str(id);
                out.push(']');
            }
            Inline::SoftBreak => out.push(' '),
            Inline::HardBreak => out.push('\n'),
        }
    }
    out
}

fn collect_block_stats(
    block: &Block,
    headings: &mut Vec<HeadingOutlineEntry>,
    word_count: &mut usize,
) {
    match block {
        Block::Heading { level, id, content } => {
            let text = inlines_to_plain_text(content);
            *word_count += text.split_whitespace().count();
            headings.push(HeadingOutlineEntry {
                level: *level,
                text,
                id: id.clone(),
            });
        }
        Block::Paragraph(inlines) => {
            *word_count += inlines_to_plain_text(inlines).split_whitespace().count();
        }
        Block::CodeBlock { code, .. } => {
            *word_count += code.split_whitespace().count();
        }
        Block::BlockQuote(inner) | Block::Alert { blocks: inner, .. } => {
            for b in inner {
                collect_block_stats(b, headings, word_count);
            }
        }
        Block::List { items, .. } => {
            for item in items {
                for b in &item.blocks {
                    collect_block_stats(b, headings, word_count);
                }
            }
        }
        Block::Table { headers, rows, .. } => {
            for h in headers {
                *word_count += inlines_to_plain_text(h).split_whitespace().count();
            }
            for r in rows {
                for c in r {
                    *word_count += inlines_to_plain_text(c).split_whitespace().count();
                }
            }
        }
        Block::MathBlock { tex } => {
            *word_count += tex.split_whitespace().count();
        }
        Block::Figure { alt, caption, .. } => {
            *word_count += alt.split_whitespace().count();
            if let Some(cap) = caption {
                *word_count += inlines_to_plain_text(cap).split_whitespace().count();
            }
        }
        Block::DefinitionList(items) => {
            for item in items {
                *word_count += inlines_to_plain_text(&item.term).split_whitespace().count();
                for def in &item.definitions {
                    for b in def {
                        collect_block_stats(b, headings, word_count);
                    }
                }
            }
        }
        Block::ThematicBreak | Block::OmittedFrameNotice { .. } => {}
    }
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// ---------------------------------------------------------------------------
// Native GPUI DocumentAst Renderer (shared by Reader Mode & Maximized Note preview)
// ---------------------------------------------------------------------------

type LinkClickHandler = Rc<dyn Fn(String, &mut Window, &mut App)>;
type CopyCodeHandler = Rc<dyn Fn(String, &mut Window, &mut App)>;
type FigureImageResolver<'a> = &'a dyn Fn(&str) -> Option<ReaderImageEntry>;

/// Internal link target resolved within the active Reader document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReaderAnchorTarget {
    Heading(usize),
    Footnote(String),
}

/// Format an inline footnote reference (`Inline::FootnoteRef`) as a crisp superscript citation badge.
#[must_use]
pub fn format_footnote_superscript(id: &str) -> String {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return "[?]".to_owned();
    }
    let mut sup = String::with_capacity(trimmed.len() + 2);
    let mut all_sup = true;
    for ch in trimmed.chars() {
        match ch {
            '0' => sup.push('\u{2070}'),
            '1' => sup.push('\u{00B9}'),
            '2' => sup.push('\u{00B2}'),
            '3' => sup.push('\u{00B3}'),
            '4' => sup.push('\u{2074}'),
            '5' => sup.push('\u{2075}'),
            '6' => sup.push('\u{2076}'),
            '7' => sup.push('\u{2077}'),
            '8' => sup.push('\u{2078}'),
            '9' => sup.push('\u{2079}'),
            '-' => sup.push('\u{207B}'),
            _ => {
                all_sup = false;
                break;
            }
        }
    }
    if all_sup {
        format!("[{sup}]")
    } else {
        format!("[{trimmed}]")
    }
}

fn normalize_footnote_fragment_id(frag: &str) -> String {
    let lower = frag.trim().to_ascii_lowercase();
    for prefix in [
        "omasium-footnote-",
        "cite_note-",
        "cite-note-",
        "footnote-",
        "endnote-",
        "fnref-",
        "fnref:",
        "fn-",
        "fn:",
        "note-",
    ] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return rest.trim().to_owned();
        }
    }
    if let Some(rest) = lower.strip_prefix("fn")
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return rest.to_owned();
    }
    lower
}

/// Resolve a bare `#fragment` or same-document `https://.../page#fragment` click
/// into an in-document heading or footnote jump target.
#[must_use]
pub fn resolve_in_document_anchor(
    href: &str,
    page_url: Option<&str>,
    headings: &[HeadingOutlineEntry],
    footnotes: &[FootnoteDefinition],
) -> Option<ReaderAnchorTarget> {
    let trimmed = href.trim();
    let frag = if let Some(bare) = trimmed.strip_prefix('#') {
        bare
    } else if let Some((base_part, f)) = trimmed.split_once('#') {
        let cur = page_url.map(strip_url_fragment).unwrap_or("");
        if cur.is_empty()
            || strip_url_fragment(base_part).trim_end_matches('/') != cur.trim_end_matches('/')
        {
            return None;
        }
        f
    } else {
        return None;
    };

    let decoded_frag = percent_decode_bytes(frag, 512)
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_else(|| frag.to_owned());
    let frag_trimmed = decoded_frag.trim();
    if frag_trimmed.is_empty() {
        return None;
    }

    // 1. Check footnote definitions (`#omasium-footnote-1`, `#cite_note-1`, `#fn-1`, etc.).
    let norm_fn = normalize_footnote_fragment_id(frag_trimmed);
    let looks_like_fn = frag_trimmed
        .to_ascii_lowercase()
        .starts_with("omasium-footnote-")
        || frag_trimmed.to_ascii_lowercase().starts_with("cite_note-")
        || frag_trimmed.to_ascii_lowercase().starts_with("footnote-")
        || frag_trimmed.to_ascii_lowercase().starts_with("fn");
    if let Some(fn_def) = footnotes.iter().find(|f| {
        let fid = f.id.trim().to_ascii_lowercase();
        fid == norm_fn
            || fid == frag_trimmed.to_ascii_lowercase()
            || norm_fn.ends_with(&format!("-{fid}"))
    }) {
        return Some(ReaderAnchorTarget::Footnote(fn_def.id.clone()));
    }
    if looks_like_fn && !footnotes.is_empty() {
        return Some(ReaderAnchorTarget::Footnote(norm_fn));
    }

    // 2. Check heading IDs (exact, case-insensitive, underscore-normalized, or slugified title).
    let needle_slug = slugify_title(&frag_trimmed.replace('_', " "));
    let frag_lower = frag_trimmed.to_ascii_lowercase();
    if let Some(h_idx) = headings.iter().position(|h| {
        h.id.as_deref().is_some_and(|id| {
            id == frag_trimmed
                || id.eq_ignore_ascii_case(frag_trimmed)
                || slugify_title(&id.replace('_', " ")) == needle_slug
        }) || slugify_title(&h.text) == needle_slug
            || h.text.trim().to_ascii_lowercase() == frag_lower
    }) {
        return Some(ReaderAnchorTarget::Heading(h_idx));
    }

    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HeaderPresentation {
    title: Option<String>,
    kickers: Vec<String>,
    skipped_h1_block: Option<usize>,
    skipped_kicker_blocks: std::collections::BTreeSet<usize>,
}

fn normalize_title_for_match(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn titles_match_normalized(meta_title: &str, h1_text: &str) -> bool {
    let meta = normalize_title_for_match(meta_title);
    let h1 = normalize_title_for_match(h1_text);
    if meta.is_empty() || h1.is_empty() {
        return false;
    }
    if meta == h1 {
        return true;
    }
    for sep in [" · ", " - ", " | ", " — ", " – ", " : "] {
        if let Some(rest) = meta.strip_prefix(&h1)
            && rest.starts_with(sep)
        {
            return true;
        }
        if let Some(rest) = h1.strip_prefix(&meta)
            && rest.starts_with(sep)
        {
            return true;
        }
    }
    false
}

/// Search the first 3 blocks for an H1 matching `meta.title` (normalized) so the
/// Reader header never duplicates the article H1, lifting any preceding kicker
/// paragraph(s) into a quiet eyebrow above the title.
fn extract_header_presentation(doc: &DocumentAst) -> HeaderPresentation {
    let meta_title = doc
        .metadata
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let search_limit = doc.blocks.len().min(3);
    for (idx, block) in doc.blocks.iter().take(search_limit).enumerate() {
        if let Block::Heading {
            level: 1, content, ..
        } = block
        {
            let h1_text = inlines_to_plain_text(content).trim().to_owned();
            if h1_text.is_empty() {
                continue;
            }
            let matches = match meta_title {
                Some(mt) => titles_match_normalized(mt, &h1_text),
                None => true,
            };
            if matches {
                let mut kickers = Vec::new();
                let mut skipped_kicker_blocks = std::collections::BTreeSet::new();
                for (k_idx, prev) in doc.blocks.iter().take(idx).enumerate() {
                    if let Block::Paragraph(inlines) = prev {
                        let text = inlines_to_plain_text(inlines).trim().to_owned();
                        if !text.is_empty() && text.len() <= 160 {
                            kickers.push(text);
                            skipped_kicker_blocks.insert(k_idx);
                        }
                    }
                }
                return HeaderPresentation {
                    title: Some(h1_text),
                    kickers,
                    skipped_h1_block: Some(idx),
                    skipped_kicker_blocks,
                };
            }
        }
    }

    HeaderPresentation {
        title: meta_title.map(str::to_owned),
        kickers: Vec::new(),
        skipped_h1_block: None,
        skipped_kicker_blocks: std::collections::BTreeSet::new(),
    }
}

/// Format clean editorial meta for the Reader eyebrow (`Site · N min read`).
#[must_use]
fn format_reader_eyebrow(meta: &DocumentMetadata, report: &ExtractionReport) -> String {
    if report.adapter == AdapterKind::Wikipedia
        && meta
            .url
            .as_deref()
            .is_some_and(|url| host_from_url(url).ends_with(".wikipedia.org"))
    {
        return format!("Wikipedia  ·  {} min read", report.reading_time_min.max(1));
    }
    let mut parts = Vec::new();
    if let Some(site) = meta
        .site
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(site.to_owned());
    } else if let Some(url) = meta.url.as_deref() {
        let host = host_from_url(url);
        if !host.is_empty() {
            parts.push(host);
        }
    }
    if let Some(author) = meta
        .author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(author.to_owned());
    }
    if let Some(published) = meta
        .published
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let date = published
            .split_once('T')
            .filter(|(ymd, _)| ymd.len() == 10 && ymd.as_bytes()[4] == b'-')
            .map_or(published, |(ymd, _)| ymd);
        // Some publishers emit JavaScript Date.toString() rather than ISO 8601.
        let date = date
            .split_once(" GMT")
            .and_then(|(stamp, _)| stamp.rsplit_once(' '))
            .map_or(date, |(day, _)| day);
        parts.push(date.to_owned());
    }
    parts.push(format!("{} min read", report.reading_time_min.max(1)));
    parts.join(" · ")
}

#[derive(Clone, Copy, Debug, Default)]
struct ActiveInlineFlags {
    bold: bool,
    italic: bool,
    strike: bool,
    link: bool,
}

#[derive(Debug, Default)]
struct FlattenedInlines {
    text: String,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    font_overrides: Vec<(Range<usize>, SharedString)>,
    links: Vec<(Range<usize>, String)>,
}

fn build_highlight_style(flags: ActiveInlineFlags, theme: &Theme) -> Option<HighlightStyle> {
    if !flags.bold && !flags.italic && !flags.strike && !flags.link {
        return None;
    }
    let mut style = HighlightStyle::default();
    if flags.bold {
        style.font_weight = Some(FontWeight::BOLD);
    }
    if flags.italic {
        // Keep italic prose in `foreground` (never dimmed to `secondary`).
        style.font_style = Some(FontStyle::Italic);
    }
    if flags.strike {
        style.color = Some(rgb(theme.muted).into());
        style.strikethrough = Some(StrikethroughStyle {
            thickness: px(1.),
            color: Some(rgb(theme.muted).into()),
        });
    }
    if flags.link {
        style.color = Some(rgb(Theme::mix_rgb(theme.foreground, theme.accent, 0.78)).into());
        style.underline = Some(UnderlineStyle {
            thickness: px(1.),
            color: Some(rgb(Theme::mix_rgb(theme.background, theme.accent, 0.38)).into()),
            wavy: false,
        });
    }
    Some(style)
}

fn flatten_inlines_into(
    inlines: &[Inline],
    flags: ActiveInlineFlags,
    theme: &Theme,
    out: &mut FlattenedInlines,
) {
    for inline in inlines {
        match inline {
            Inline::Text(text) => {
                if text.is_empty() {
                    continue;
                }
                let start = out.text.len();
                out.text.push_str(text);
                let end = out.text.len();
                if let Some(style) = build_highlight_style(flags, theme) {
                    out.highlights.push((start..end, style));
                }
            }
            Inline::Code(code) => {
                if code.is_empty() {
                    continue;
                }
                let start = out.text.len();
                out.text.push_str(code);
                let end = out.text.len();
                let mut style = build_highlight_style(flags, theme).unwrap_or_default();
                if !flags.link {
                    style.color = Some(rgb(theme.accent).into());
                }
                style.background_color = Some(rgb(theme.field).into());
                out.highlights.push((start..end, style));
                out.font_overrides
                    .push((start..end, theme.font_mono.clone()));
            }
            Inline::Strong(inner) => {
                let mut next = flags;
                next.bold = true;
                flatten_inlines_into(inner, next, theme, out);
            }
            Inline::Emphasis(inner) => {
                let mut next = flags;
                next.italic = true;
                flatten_inlines_into(inner, next, theme, out);
            }
            Inline::Strikethrough(inner) => {
                let mut next = flags;
                next.strike = true;
                flatten_inlines_into(inner, next, theme, out);
            }
            Inline::Link { href, content, .. } => {
                let mut next = flags;
                next.link = true;
                let start = out.text.len();
                if inlines_to_plain_text(content).trim().is_empty() {
                    out.text.push_str(href);
                    let end = out.text.len();
                    if end > start
                        && let Some(style) = build_highlight_style(next, theme)
                    {
                        out.highlights.push((start..end, style));
                    }
                } else {
                    flatten_inlines_into(content, next, theme, out);
                }
                let end = out.text.len();
                if end > start && !href.trim().is_empty() {
                    out.links.push((start..end, href.clone()));
                }
            }
            Inline::Image { alt, src, .. } => {
                let label = if alt.is_empty() {
                    format!("[Image: {src}]")
                } else {
                    format!("[Image: {alt}]")
                };
                let start = out.text.len();
                out.text.push_str(&label);
                let end = out.text.len();
                let mut style = build_highlight_style(flags, theme).unwrap_or_default();
                style.color = Some(rgb(theme.muted).into());
                out.highlights.push((start..end, style));
            }
            Inline::MathInline(tex) => {
                if tex.is_empty() {
                    continue;
                }
                let start = out.text.len();
                out.text.push_str(tex);
                let end = out.text.len();
                let mut style = build_highlight_style(flags, theme).unwrap_or_default();
                style.color = Some(rgb(theme.warning).into());
                style.background_color = Some(rgb(theme.field).into());
                out.highlights.push((start..end, style));
                out.font_overrides
                    .push((start..end, theme.font_mono.clone()));
            }
            Inline::FootnoteRef(id) => {
                let label = format_footnote_superscript(id);
                let start = out.text.len();
                out.text.push_str(&label);
                let end = out.text.len();
                let mut style = build_highlight_style(flags, theme).unwrap_or_default();
                style.color = Some(rgb(theme.accent).into());
                style.background_color = Some(rgb(theme.wash).into());
                style.font_weight = Some(FontWeight::MEDIUM);
                out.highlights.push((start..end, style));
                out.font_overrides
                    .push((start..end, theme.font_mono.clone()));
                if end > start {
                    out.links
                        .push((start..end, format!("#omasium-footnote-{}", id.trim())));
                }
            }
            Inline::SoftBreak => out.text.push(' '),
            Inline::HardBreak => out.text.push('\n'),
        }
    }
}

fn flatten_inlines(inlines: &[Inline], theme: &Theme) -> FlattenedInlines {
    let mut out = FlattenedInlines::default();
    flatten_inlines_into(inlines, ActiveInlineFlags::default(), theme, &mut out);
    out
}

/// Render all blocks (and footnotes) of an [`omasium_extract::DocumentAst`] natively in GPUI.
pub fn render_document_ast_blocks(
    doc: &DocumentAst,
    base_font_size: f32,
    selected_heading: Option<usize>,
    theme: &Theme,
) -> Vec<AnyElement> {
    let mut ctx = BlockRenderContext {
        heading_cursor: 0,
        inline_id: 0,
        table_id: 0,
        code_id: 0,
        figure_id: 0,
        column_max_w: 680.0,
        selected_heading,
        selected_footnote: None,
        on_link_click: None,
        on_copy_code: None,
        image_resolver: None,
        theme,
    };
    let mut elements = Vec::with_capacity(doc.blocks.len() + 1);
    for block in &doc.blocks {
        elements.push(render_block(block, base_font_size, &mut ctx));
    }
    if let Some(footnotes) = render_footnotes(doc, base_font_size, &mut ctx) {
        elements.push(footnotes);
    }
    elements
}

struct BlockRenderContext<'a> {
    heading_cursor: usize,
    inline_id: usize,
    table_id: usize,
    code_id: usize,
    figure_id: usize,
    column_max_w: f32,
    selected_heading: Option<usize>,
    selected_footnote: Option<&'a str>,
    on_link_click: Option<LinkClickHandler>,
    on_copy_code: Option<CopyCodeHandler>,
    image_resolver: Option<FigureImageResolver<'a>>,
    theme: &'a Theme,
}

fn render_footnotes(
    doc: &DocumentAst,
    base_font_size: f32,
    ctx: &mut BlockRenderContext<'_>,
) -> Option<AnyElement> {
    if doc.footnotes.is_empty() {
        return None;
    }
    let fn_size = (base_font_size - 2.0).max(11.);
    let selected_fn = ctx.selected_footnote;
    Some(
        div()
            .mt(px(24.))
            .pt(px(14.))
            .border_t_1()
            .border_color(rgb(ctx.theme.hairline))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px((base_font_size - 3.0).max(11.)))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(ctx.theme.muted))
                    .child("Footnotes"),
            )
            .children(doc.footnotes.iter().map(|fn_def| {
                let is_selected =
                    selected_fn.is_some_and(|sel| sel.eq_ignore_ascii_case(&fn_def.id));
                let saved_cursor = ctx.heading_cursor;
                ctx.heading_cursor = usize::MAX;
                let children: Vec<AnyElement> = fn_def
                    .blocks
                    .iter()
                    .map(|b| render_block(b, fn_size, ctx))
                    .collect();
                ctx.heading_cursor = saved_cursor;
                div()
                    .relative()
                    .px(px(6.))
                    .py(px(4.))
                    .rounded(px(4.))
                    .when(is_selected, |el| {
                        el.bg(rgb(ctx.theme.wash)).child(
                            div()
                                .absolute()
                                .left_0()
                                .top(px(3.))
                                .bottom(px(3.))
                                .w(px(2.))
                                .rounded(px(1.))
                                .bg(rgb(ctx.theme.accent)),
                        )
                    })
                    .flex()
                    .gap(px(8.))
                    .text_size(px(fn_size))
                    .text_color(rgb(if is_selected {
                        ctx.theme.foreground
                    } else {
                        ctx.theme.muted
                    }))
                    .child(
                        div()
                            .flex_none()
                            .font_family(ctx.theme.font_mono.clone())
                            .text_color(rgb(if is_selected {
                                ctx.theme.accent
                            } else {
                                ctx.theme.muted
                            }))
                            .child(format!("[{}]", fn_def.id)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .children(children),
                    )
            }))
            .into_any_element(),
    )
}

fn render_inlines(
    inlines: &[Inline],
    font_size: f32,
    line_height_px: f32,
    base_color: u32,
    ctx: &mut BlockRenderContext<'_>,
) -> AnyElement {
    let flat = flatten_inlines(inlines, ctx.theme);
    let mut styled = StyledText::new(flat.text);
    if !flat.highlights.is_empty() {
        styled = styled.with_highlights(flat.highlights);
    }
    if !flat.font_overrides.is_empty() {
        styled = styled.with_font_family_overrides(flat.font_overrides);
    }

    let text_el: AnyElement = if !flat.links.is_empty()
        && let Some(handler) = ctx.on_link_click.clone()
    {
        let elem_idx = ctx.inline_id;
        ctx.inline_id = ctx.inline_id.saturating_add(1);
        let ranges: Vec<Range<usize>> = flat.links.iter().map(|(r, _)| r.clone()).collect();
        let hrefs: Vec<String> = flat.links.into_iter().map(|(_, href)| href).collect();
        InteractiveText::new(("reader-inline-text", elem_idx), styled)
            .on_click(ranges, move |range_ix, window, cx| {
                if let Some(href) = hrefs.get(range_ix) {
                    handler(href.clone(), window, cx);
                }
            })
            .into_any_element()
    } else {
        styled.into_any_element()
    };

    div()
        .w_full()
        .text_size(px(font_size))
        .line_height(px(line_height_px))
        .text_color(rgb(base_color))
        .child(text_el)
        .into_any_element()
}

/// Render the ranked HN list using the normal sanitized story and discussion links.
/// Preserve the source AST for Markdown copy and fall back for unfamiliar list shapes.
fn render_story_list(
    items: &[ListItem],
    start: u64,
    size: f32,
    ctx: &mut BlockRenderContext<'_>,
) -> Option<AnyElement> {
    let theme = ctx.theme;
    let handler = ctx.on_link_click.as_ref()?.clone();
    let mut rows = Vec::with_capacity(items.len());
    let meta_size = (size * 0.81).round().max(12.);
    for (index, item) in items.iter().enumerate() {
        let [Block::Paragraph(line)] = item.blocks.as_slice() else {
            return None;
        };
        let [Inline::Link { href, content, .. }, rest @ ..] = line.as_slice() else {
            return None;
        };
        let href = href.clone();
        let open = handler.clone();
        let title = inlines_to_plain_text(content);
        let mut details = rest.to_vec();
        if let Some(Inline::Text(domain)) = details.first_mut() {
            *domain = domain
                .trim_start_matches([' ', '·'])
                .trim_start_matches('(')
                .trim_end_matches(')')
                .to_owned();
        }
        let accent = theme.accent;
        let headline = div()
            .id(("reader-story", index))
            .role(Role::Link)
            .aria_label(title.clone())
            .focusable()
            .tab_stop(true)
            .focus_visible(|style| style.underline())
            .text_size(px(size))
            .line_height(px((size * 1.4).round()))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(theme.foreground))
            .cursor_pointer()
            .hover(move |style| style.text_color(rgb(accent)).underline())
            .on_click(move |_, window, cx| open(href.clone(), window, cx))
            .child(title);
        rows.push(
            div()
                .w_full()
                .flex()
                .items_start()
                .gap(px(14.))
                .py(px((size * 0.75).round()))
                .when(index > 0, |row| {
                    row.border_t_1().border_color(rgb(theme.hairline))
                })
                .child(
                    div()
                        .flex_none()
                        .w(px(size * 2.))
                        .flex()
                        .justify_end()
                        .font_family(theme.font_mono.clone())
                        .text_size(px(meta_size))
                        .line_height(px((size * 1.4).round()))
                        .text_color(rgb(theme.muted))
                        .child(format!("{:02}", start.saturating_add(index as u64))),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(headline)
                        .child(
                            div()
                                .font_family(theme.font_sans.clone())
                                .child(render_inlines(
                                    &details,
                                    meta_size,
                                    meta_size * 1.45,
                                    theme.secondary,
                                    ctx,
                                )),
                        ),
                )
                .into_any_element(),
        );
    }
    Some(
        div()
            .flex()
            .flex_col()
            .w_full()
            .children(rows)
            .into_any_element(),
    )
}

fn render_block(block: &Block, font_size: f32, ctx: &mut BlockRenderContext<'_>) -> AnyElement {
    let theme = ctx.theme;
    let body_lh = (font_size * 1.6).round();

    match block {
        Block::Heading { level, content, .. } => {
            let idx = ctx.heading_cursor;
            ctx.heading_cursor = ctx.heading_cursor.saturating_add(1);
            let is_selected = ctx.selected_heading == Some(idx);
            let (h_size, h_lh, mt_px, mb_px) = match level {
                1 => (
                    (font_size * 1.75).round(),
                    (font_size * 1.75 * 1.2).round(),
                    (font_size * 1.55).round(),
                    (font_size * 0.5).round(),
                ),
                2 => (
                    (font_size * 1.5).round(),
                    (font_size * 1.5 * 1.25).round(),
                    (font_size * 1.55).round(),
                    (font_size * 0.5).round(),
                ),
                3 => (
                    (font_size * 1.2).round(),
                    (font_size * 1.2 * 1.3).round(),
                    (font_size * 1.05).round(),
                    (font_size * 0.4).round(),
                ),
                _ => (
                    (font_size * 1.05).round(),
                    (font_size * 1.05 * 1.35).round(),
                    (font_size * 1.25).round(),
                    (font_size * 0.35).round(),
                ),
            };
            div()
                .relative()
                .mt(px(mt_px))
                .mb(px(mb_px))
                .when(is_selected, |el| {
                    // Subtle margin marker outside text column so heading text never shifts horizontally.
                    el.child(
                        div()
                            .absolute()
                            .left(px(-12.))
                            .top(px(3.))
                            .bottom(px(3.))
                            .w(px(2.))
                            .rounded(px(1.))
                            .bg(rgb(theme.accent)),
                    )
                })
                .text_size(px(h_size))
                .line_height(px(h_lh))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(theme.foreground))
                .child(inlines_to_plain_text(content))
                .into_any_element()
        }
        Block::Paragraph(inlines) => div()
            .mb(px(font_size))
            .child(render_inlines(
                inlines,
                font_size,
                body_lh,
                theme.foreground,
                ctx,
            ))
            .into_any_element(),
        Block::CodeBlock { language, code } => {
            let code_idx = ctx.code_id;
            ctx.code_id = ctx.code_id.saturating_add(1);
            let code_size = (font_size - 2.0).max(11.);
            let code_lh = (code_size * 1.5).round();
            let lang_label = language
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("code")
                .to_owned();
            let copy_btn = ctx.on_copy_code.clone().map(|handler| {
                let payload = code.clone();
                div()
                    .id(("reader-code-copy", code_idx))
                    .role(Role::Button)
                    .aria_label("Copy code block")
                    .cursor_pointer()
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .font_family(theme.font_sans.clone())
                    .text_size(px(theme.text_meta()))
                    .text_color(rgb(theme.muted))
                    .hover(|st| st.bg(rgb(theme.wash)).text_color(rgb(theme.foreground)))
                    .on_click(move |_, window, cx| {
                        handler(payload.clone(), window, cx);
                    })
                    .child(icon_svg(Icon::Copy, 12., theme.muted))
                    .child("Copy")
            });
            div()
                .my(px(font_size))
                .rounded(px(6.))
                .bg(rgb(theme.field))
                .border_1()
                .border_color(rgb(theme.hairline))
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(px(10.))
                        .py(px(5.))
                        .border_b_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(rgb(theme.wash))
                                .text_size(px(theme.text_meta()))
                                .font_family(theme.font_mono.clone())
                                .text_color(rgb(theme.muted))
                                .child(lang_label),
                        )
                        .when_some(copy_btn, |bar, btn| bar.child(btn)),
                )
                .child(
                    div()
                        .id(("reader-code-scroll", code_idx))
                        .w_full()
                        .overflow_x_scroll()
                        .p(px(12.))
                        .font_family(theme.font_mono.clone())
                        .text_size(px(code_size))
                        .line_height(px(code_lh))
                        .text_color(rgb(theme.foreground))
                        .child(code.clone()),
                )
                .into_any_element()
        }
        Block::BlockQuote(inner) => {
            let children: Vec<AnyElement> = inner
                .iter()
                .map(|b| render_block(b, font_size, ctx))
                .collect();
            div()
                .my(px(font_size))
                .pl(px(16.))
                .border_l_2()
                .border_color(rgb(theme.border))
                .text_color(rgb(theme.secondary))
                .flex()
                .flex_col()
                .children(children)
                .into_any_element()
        }
        Block::Alert { kind, blocks } => {
            let accent_color = match kind {
                AlertKind::Note => theme.info,
                AlertKind::Tip => theme.success,
                AlertKind::Important => theme.ansi[5],
                AlertKind::Warning => theme.warning,
                AlertKind::Caution => theme.danger,
            };
            let children: Vec<AnyElement> = blocks
                .iter()
                .map(|b| render_block(b, font_size, ctx))
                .collect();
            div()
                .relative()
                .overflow_hidden()
                .my(px(font_size))
                .pl(px(15.))
                .pr(px(12.))
                .py(px(10.))
                .rounded(px(6.))
                .bg(rgb(theme.field))
                .border_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(3.))
                        .bg(rgb(accent_color)),
                )
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(accent_color))
                        .child(kind.gfm_tag()),
                )
                .children(children)
                .into_any_element()
        }
        Block::List {
            ordered,
            start,
            items,
        } => {
            let rendered_items: Vec<AnyElement> = items
                .iter()
                .enumerate()
                .map(|(idx, item)| {
                    let marker = match item.checked {
                        Some(true) => "☑".to_owned(),
                        Some(false) => "☐".to_owned(),
                        None if *ordered => format!("{}.", start + idx as u64),
                        None => "•".to_owned(),
                    };
                    let item_blocks: Vec<AnyElement> = item
                        .blocks
                        .iter()
                        .map(|b| match b {
                            Block::Paragraph(inlines) => {
                                render_inlines(inlines, font_size, body_lh, theme.foreground, ctx)
                            }
                            other => render_block(other, font_size, ctx),
                        })
                        .collect();
                    div()
                        .flex()
                        .items_start()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_none()
                                .min_w(px(18.))
                                .text_size(px(font_size))
                                .line_height(px(body_lh))
                                .text_color(rgb(theme.muted))
                                .child(marker),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .children(item_blocks),
                        )
                        .into_any_element()
                })
                .collect();
            div()
                .mb(px(font_size))
                .pl(px(8.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .children(rendered_items)
                .into_any_element()
        }
        Block::Table {
            headers,
            alignments,
            rows,
        } => {
            let table_idx = ctx.table_id;
            ctx.table_id = ctx.table_id.saturating_add(1);
            let cell_size = (font_size - 1.5).max(11.);
            let cell_lh = (cell_size * 1.45).round();
            let col_count = headers
                .len()
                .max(rows.iter().map(Vec::len).max().unwrap_or(0))
                .max(1);
            let is_wide = col_count > 3;
            let is_infobox_kv = col_count == 2
                && (headers.is_empty()
                    || headers.iter().all(|h| {
                        let t = inlines_to_plain_text(h);
                        let lower = t.trim().to_ascii_lowercase();
                        lower.is_empty()
                            || matches!(
                                lower.as_str(),
                                "property" | "value" | "field" | "details" | "fact" | "key"
                            )
                    }));
            let align_cell = |col_idx: usize| -> gpui::Div {
                let mut cell = div().px(px(10.)).py(px(7.));
                if is_wide {
                    cell = cell.flex_1().min_w(px(132.));
                } else if is_infobox_kv && col_idx == 0 {
                    cell = cell.w(px(164.)).flex_none();
                } else {
                    cell = cell.flex_1().min_w_0();
                }
                if col_idx > 0 {
                    cell = cell.border_l_1().border_color(rgb(theme.hairline));
                }
                if let Some(TableAlign::Right) = alignments.get(col_idx) {
                    cell = cell.flex().justify_end();
                } else if let Some(TableAlign::Center) = alignments.get(col_idx) {
                    cell = cell.flex().justify_center();
                }
                cell
            };
            let header_row = (!headers.is_empty()).then(|| {
                let cells: Vec<AnyElement> = headers
                    .iter()
                    .enumerate()
                    .map(|(c_idx, h)| {
                        align_cell(c_idx)
                            .child(render_inlines(h, cell_size, cell_lh, theme.foreground, ctx))
                            .into_any_element()
                    })
                    .collect();
                div()
                    .w_full()
                    .flex()
                    .bg(rgb(theme.field))
                    .border_b_1()
                    .border_color(rgb(theme.hairline))
                    .font_weight(FontWeight::SEMIBOLD)
                    .children(cells)
            });
            let body_rows: Vec<AnyElement> = rows
                .iter()
                .enumerate()
                .map(|(r_idx, row)| {
                    let cells: Vec<AnyElement> = row
                        .iter()
                        .enumerate()
                        .map(|(c_idx, cell)| {
                            let is_key_col = is_infobox_kv && c_idx == 0;
                            let color = if is_key_col {
                                theme.secondary
                            } else {
                                theme.foreground
                            };
                            align_cell(c_idx)
                                .when(is_key_col, |el| el.font_weight(FontWeight::MEDIUM))
                                .child(render_inlines(cell, cell_size, cell_lh, color, ctx))
                                .into_any_element()
                        })
                        .collect();
                    div()
                        .w_full()
                        .flex()
                        .when(r_idx % 2 == 1, |el| el.bg(rgb(theme.wash)))
                        .when(r_idx > 0, |el| {
                            el.border_t_1().border_color(rgb(theme.hairline))
                        })
                        .children(cells)
                        .into_any_element()
                })
                .collect();
            let table_inner = div()
                .w_full()
                .when(is_wide, |el| el.min_w(px((col_count as f32) * 136.0)))
                .flex()
                .flex_col()
                .when_some(header_row, |tbl, hdr| tbl.child(hdr))
                .children(body_rows);
            div()
                .my(px(font_size))
                .rounded(px(6.))
                .border_1()
                .border_color(rgb(theme.hairline))
                .overflow_hidden()
                .child(
                    div()
                        .id(("reader-table-scroll", table_idx))
                        .w_full()
                        .overflow_x_scroll()
                        .child(table_inner),
                )
                .into_any_element()
        }
        Block::MathBlock { tex } => {
            let code_idx = ctx.code_id;
            ctx.code_id = ctx.code_id.saturating_add(1);
            let math_size = (font_size - 1.0).max(12.);
            let copy_btn = ctx.on_copy_code.clone().map(|handler| {
                let payload = tex.clone();
                div()
                    .id(("reader-math-copy", code_idx))
                    .role(Role::Button)
                    .aria_label("Copy TeX equation")
                    .cursor_pointer()
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .font_family(theme.font_sans.clone())
                    .text_size(px(theme.text_meta()))
                    .text_color(rgb(theme.muted))
                    .hover(|st| st.bg(rgb(theme.wash)).text_color(rgb(theme.foreground)))
                    .on_click(move |_, window, cx| {
                        handler(payload.clone(), window, cx);
                    })
                    .child(icon_svg(Icon::Copy, 12., theme.muted))
                    .child("Copy")
            });
            div()
                .my(px(font_size))
                .rounded(px(6.))
                .bg(rgb(theme.field))
                .border_1()
                .border_color(rgb(theme.hairline))
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(px(10.))
                        .py(px(4.))
                        .border_b_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(rgb(theme.wash))
                                .font_family(theme.font_mono.clone())
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .child("TeX"),
                        )
                        .when_some(copy_btn, |bar, btn| bar.child(btn)),
                )
                .child(
                    div()
                        .id(("reader-math-scroll", code_idx))
                        .w_full()
                        .overflow_x_scroll()
                        .p(px(12.))
                        .font_family(theme.font_mono.clone())
                        .text_size(px(math_size))
                        .line_height(px((math_size * 1.45).round()))
                        .text_color(rgb(theme.warning))
                        .child(tex.clone()),
                )
                .into_any_element()
        }
        Block::Figure {
            src,
            alt,
            title,
            caption,
        } => {
            let fig_idx = ctx.figure_id;
            ctx.figure_id = ctx.figure_id.saturating_add(1);
            let cap_size = (font_size - 2.0).max(12.);
            let cap_lh = (cap_size * 1.45).round();
            let image_label = if !alt.trim().is_empty() {
                alt.trim().to_owned()
            } else {
                src.rsplit('/').next().unwrap_or(src).to_owned()
            };
            let caption_el: Option<AnyElement> = if let Some(cap_inlines) = caption
                && !inlines_to_plain_text(cap_inlines).trim().is_empty()
            {
                Some(render_inlines(
                    cap_inlines,
                    cap_size,
                    cap_lh,
                    theme.muted,
                    ctx,
                ))
            } else if let Some(t) = title.as_deref().map(str::trim).filter(|s| !s.is_empty())
                && t != alt.trim()
            {
                Some(
                    div()
                        .text_size(px(cap_size))
                        .line_height(px(cap_lh))
                        .text_color(rgb(theme.muted))
                        .child(t.to_owned())
                        .into_any_element(),
                )
            } else {
                None
            };

            let resolved_entry = ctx.image_resolver.and_then(|resolver| resolver(src));
            let media_el: AnyElement = match resolved_entry {
                Some(ReaderImageEntry::Ready(decoded)) => {
                    let is_svg = decoded.image.format() == ImageFormat::Svg;
                    let (disp_w, disp_h) = compute_figure_display_size(
                        decoded.width,
                        decoded.height,
                        ctx.column_max_w - 2.0,
                        is_svg,
                    );
                    div()
                        .id(("reader-figure-img", fig_idx))
                        .w_full()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .rounded(px(8.))
                                .overflow_hidden()
                                .border_1()
                                .border_color(rgb(theme.hairline))
                                .bg(rgb(theme.field))
                                .child(
                                    img(ImageSource::Image(Arc::clone(&decoded.image)))
                                        .w(px(disp_w))
                                        .h(px(disp_h))
                                        .object_fit(ObjectFit::Contain),
                                ),
                        )
                        .into_any_element()
                }
                Some(ReaderImageEntry::Loading) => div()
                    .px(px(14.))
                    .py(px(14.))
                    .rounded(px(8.))
                    .bg(rgb(theme.field))
                    .border_1()
                    .border_color(rgb(theme.hairline))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(icon_svg(Icon::Image, 15., theme.muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(theme.font_sans.clone())
                            .text_size(px(theme.text_meta()))
                            .line_height(px((theme.text_meta() * 1.45).round()))
                            .text_color(rgb(theme.muted))
                            .child(format!("Loading figure · {image_label}")),
                    )
                    .into_any_element(),
                Some(ReaderImageEntry::Failed(_)) | None => div()
                    .px(px(14.))
                    .py(px(12.))
                    .rounded(px(8.))
                    .bg(rgb(theme.field))
                    .border_1()
                    .border_color(rgb(theme.hairline))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(icon_svg(Icon::Image, 15., theme.muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(theme.font_sans.clone())
                            .text_size(px(theme.text_meta()))
                            .line_height(px((theme.text_meta() * 1.45).round()))
                            .text_color(rgb(theme.muted))
                            .child(image_label),
                    )
                    .into_any_element(),
            };

            div()
                .my(px((font_size * 1.25).round()))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(media_el)
                .when_some(caption_el, |fig, cap| fig.child(cap))
                .into_any_element()
        }
        Block::DefinitionList(items) => {
            let rendered: Vec<AnyElement> = items
                .iter()
                .map(|item| {
                    let defs: Vec<AnyElement> = item
                        .definitions
                        .iter()
                        .map(|def| {
                            let children: Vec<AnyElement> = def
                                .iter()
                                .map(|b| render_block(b, font_size, ctx))
                                .collect();
                            div()
                                .pl(px(16.))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .children(children)
                                .into_any_element()
                        })
                        .collect();
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(font_size))
                                .line_height(px(body_lh))
                                .child(inlines_to_plain_text(&item.term)),
                        )
                        .children(defs)
                        .into_any_element()
                })
                .collect();
            div()
                .mb(px(font_size))
                .flex()
                .flex_col()
                .gap(px(8.))
                .children(rendered)
                .into_any_element()
        }
        Block::ThematicBreak => div()
            .my(px((font_size * 1.5).round()))
            .h(px(1.))
            .w_full()
            .bg(rgb(theme.hairline))
            .into_any_element(),
        Block::OmittedFrameNotice { origin, src } => div()
            .my(px(font_size))
            .px(px(12.))
            .py(px(8.))
            .rounded(px(5.))
            .bg(rgb(theme.field))
            .border_1()
            .border_color(rgb(theme.hairline))
            .text_size(px(theme.text_meta()))
            .text_color(rgb(theme.muted))
            .child(format!("Cross-origin frame omitted: {origin} ({src})"))
            .into_any_element(),
    }
}

#[derive(IntoElement)]
struct ReaderOutlineButton {
    shell: Entity<Shell>,
    theme: Theme,
}

impl RenderOnce for ReaderOutlineButton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let outline_open = {
            let shell = self.shell.read(cx);
            shell.right_panel.open && shell.right_panel.active_tab == PanelTab::About
        };
        let shell_weak = self.shell.downgrade();
        let theme = self.theme;
        div()
            .id("reader-outline-btn")
            .role(Role::Button)
            .aria_label("Outline")
            .cursor_pointer()
            .px(px(6.))
            .py(px(2.))
            .rounded(px(4.))
            .text_size(px(theme.text_meta()))
            .when(outline_open, |el| {
                el.bg(rgb(theme.wash))
                    .text_color(rgb(theme.accent))
                    .font_weight(FontWeight::MEDIUM)
            })
            .when(!outline_open, |el| {
                el.text_color(rgb(theme.muted))
                    .hover(|s| s.text_color(rgb(theme.foreground)))
            })
            .tooltip(keybind_tooltip(
                "Toggle outline",
                Some("Ctrl Alt B"),
                &theme,
            ))
            .on_click(move |_, window, cx| {
                let _ = shell_weak.update(cx, |shell, cx| {
                    if shell.right_panel.open && shell.right_panel.active_tab == PanelTab::About {
                        shell.close_right_panel(window, cx);
                    } else {
                        shell.open_right_panel_tab(PanelTab::About, window, cx);
                    }
                });
            })
            .child("Outline")
    }
}

/// Render the full Native GPUI Reader Mode viewport (Reader strip + Rendered AST or Raw Markdown).
pub fn render_reader_viewport(
    tab_id: TabId,
    state: &ReaderTabState,
    images: &ReaderImageCache,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let tid_raw = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        tab_id.hash(&mut h);
        h.finish() as usize
    };
    let meta = &state.result.document.metadata;
    let report = &state.result.report;
    let s = state.font_size;
    let story_count = match state.result.document.blocks.as_slice() {
        [
            Block::List {
                ordered: true,
                items,
                ..
            },
        ] if report.adapter == AdapterKind::HackerNews => Some(items.len()),
        _ => None,
    };
    let measure = if story_count.is_some() {
        0.72
    } else if state.font_family == ReaderFontFamily::Mono {
        0.61
    } else {
        0.58
    };
    let column_max_w = (state.measure_ch as f32 * s * measure).clamp(480.0, 960.0);
    let prose_font = match state.font_family {
        ReaderFontFamily::Sans => theme.font_sans.clone(),
        ReaderFontFamily::Serif => theme.font_serif.clone(),
        ReaderFontFamily::Mono => theme.font_mono.clone(),
    };

    let scroll_y = (-f32::from(state.scroll_handle.offset().y)).max(0.0);
    let max_y = f32::from(state.scroll_handle.max_offset().y).max(0.0);
    let reading_progress = if max_y > 1.0 {
        (scroll_y / max_y).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let view_pill =
        |id: &'static str,
         label: &'static str,
         shortcut: Option<&'static str>,
         active: bool,
         on_click: fn(&mut Shell, &mut Window, &mut Context<Shell>)| {
            div()
                .id((id, tid_raw))
                .role(Role::Button)
                .aria_label(label)
                .cursor_pointer()
                .px(px(8.))
                .py(px(2.))
                .rounded(px(3.))
                .text_size(px(theme.text_meta()))
                .when(active, |el| {
                    el.bg(rgb(theme.selection))
                        .text_color(rgb(theme.foreground))
                        .font_weight(FontWeight::MEDIUM)
                })
                .when(!active, |el| {
                    el.text_color(rgb(theme.muted))
                        .hover(|st| st.text_color(rgb(theme.foreground)))
                })
                .tooltip(keybind_tooltip(label, shortcut, theme))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.focus_tab_pane_if_split(tab_id, window, cx);
                    on_click(this, window, cx);
                }))
                .child(label)
        };

    let text_tab = |id: &'static str,
                    label: &'static str,
                    tip_label: &'static str,
                    shortcut: Option<&'static str>,
                    active: bool,
                    on_click: fn(&mut Shell, &mut Window, &mut Context<Shell>)| {
        div()
            .id((id, tid_raw))
            .role(Role::Button)
            .aria_label(label)
            .cursor_pointer()
            .px(px(4.))
            .py(px(2.))
            .rounded(px(3.))
            .text_size(px(theme.text_meta()))
            .text_color(rgb(if active {
                theme.foreground
            } else {
                theme.muted
            }))
            .when(active, |el| el.font_weight(FontWeight::MEDIUM))
            .hover(|st| st.text_color(rgb(theme.foreground)))
            .tooltip(keybind_tooltip(tip_label, shortcut, theme))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.focus_tab_pane_if_split(tab_id, window, cx);
                on_click(this, window, cx);
            }))
            .child(label)
    };

    let reader_strip = div()
        .id(("reader-strip", tid_raw))
        .relative()
        .flex_none()
        .w_full()
        .h(px(34.))
        .px(px(12.))
        .bg(rgb(theme.field))
        .border_b_1()
        .border_color(rgb(theme.hairline))
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(8.))
                // Sole joined pill group: Reader | Markdown | Live page
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(1.))
                        .p(px(2.))
                        .rounded(px(5.))
                        .bg(rgb(theme.background))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .child(view_pill(
                            "reader-view-rendered",
                            "Reader",
                            Some("Ctrl Alt M"),
                            state.view_mode == ReaderViewMode::Rendered,
                            |this, _, cx| this.set_reader_view_mode(ReaderViewMode::Rendered, cx),
                        ))
                        .child(view_pill(
                            "reader-view-markdown",
                            "Markdown",
                            Some("Ctrl Alt M"),
                            state.view_mode == ReaderViewMode::RawMarkdown,
                            |this, _, cx| {
                                this.set_reader_view_mode(ReaderViewMode::RawMarkdown, cx)
                            },
                        ))
                        .child(view_pill(
                            "reader-view-live",
                            "Live page",
                            Some("Ctrl Alt R"),
                            false,
                            |this, window, cx| this.exit_reader_mode(window, cx),
                        )),
                )
                .child(div().w(px(1.)).h(px(14.)).bg(rgb(theme.hairline)))
                .when(
                    matches!(&state.source, ReaderSource::LiveHtml { url, .. } if Shell::is_live_http_url(url)),
                    |row| row.child(text_tab(
                        "reader-refresh",
                        "Refresh",
                        "Refresh Reader",
                        None,
                        false,
                        |this, window, cx| this.refresh_reader(window, cx),
                    )),
                )
                // Text-only extraction mode tabs: Article · Full [· Selection]
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(text_tab(
                            "reader-mode-article",
                            "Article",
                            "Article extraction",
                            None,
                            state.extract_mode == ExtractMode::Article,
                            |this, _, cx| this.set_reader_extract_mode(ExtractMode::Article, cx),
                        ))
                        .child(
                            div()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .child("·"),
                        )
                        .child(text_tab(
                            "reader-mode-full",
                            "Full",
                            "Full document extraction",
                            None,
                            state.extract_mode == ExtractMode::Full,
                            |this, _, cx| this.set_reader_extract_mode(ExtractMode::Full, cx),
                        ))
                        .when(state.has_selection(), |row| {
                            row.child(
                                div()
                                    .text_size(px(theme.text_meta()))
                                    .text_color(rgb(theme.muted))
                                    .child("·"),
                            )
                            .child(text_tab(
                                "reader-mode-selection",
                                "Selection",
                                "Selected range extraction",
                                None,
                                state.extract_mode == ExtractMode::Selection,
                                |this, _, cx| {
                                    this.set_reader_extract_mode(ExtractMode::Selection, cx)
                                },
                            ))
                        })
                        .when(state.loading, |row| {
                            row.child(
                                div()
                                    .ml(px(6.))
                                    .text_size(px(theme.text_meta()))
                                    .text_color(rgb(theme.muted))
                                    .child("Extracting…"),
                            )
                        }),
                ),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(6.))
                // Type stepper: A− 16 A+ + Sans/Serif
                .child(text_tab(
                    "reader-font-dec",
                    "A\u{2212}",
                    "Decrease font size",
                    None,
                    false,
                    |this, _, cx| this.adjust_reader_font_size(-1.0, cx),
                ))
                .child(
                    div()
                        .font_family(theme.font_mono.clone())
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(format!("{:.0}", s)),
                )
                .child(text_tab(
                    "reader-font-inc",
                    "A+",
                    "Increase font size",
                    None,
                    false,
                    |this, _, cx| this.adjust_reader_font_size(1.0, cx),
                ))
                .child(text_tab(
                    "reader-font-family",
                    state.font_family.label(),
                    "Cycle typeface · Sans / Serif / Mono",
                    None,
                    true,
                    |this, _, cx| this.toggle_reader_font_family(cx),
                ))
                .child(
                    div()
                        .w(px(1.))
                        .h(px(14.))
                        .mx(px(2.))
                        .bg(rgb(theme.hairline)),
                )
                .child(text_tab(
                    "reader-copy-md",
                    "Copy Markdown",
                    "Copy as Markdown",
                    Some("Ctrl ⇧ M"),
                    false,
                    |this, _, cx| this.copy_active_markdown(cx),
                ))
                .child(text_tab(
                    "reader-save-rl",
                    "Save to Reading List",
                    "Save to Reading List",
                    Some("Ctrl Alt D"),
                    false,
                    |this, window, cx| this.save_active_to_reading_list(false, window, cx),
                ))
                .child(ReaderOutlineButton {
                    shell: cx.entity(),
                    theme: theme.clone(),
                }),
        )
        // 2 px accent reading-progress bar along the strip's bottom border.
        .child(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom_0()
                .h(px(2.))
                .when(reading_progress > 0.0, |bar| {
                    bar.child(
                        div()
                            .h_full()
                            .w(relative(reading_progress))
                            .bg(rgb(theme.accent)),
                    )
                }),
        );

    let eyebrow_meta = story_count
        .map(|count| format!("news.ycombinator.com  ·  {count} stories"))
        .unwrap_or_else(|| format_reader_eyebrow(meta, report));

    let mut scroll_children: Vec<AnyElement> = Vec::new();
    let mut target_scroll_child: Option<usize> = None;
    let mut footnotes_scroll_child: Option<usize> = None;

    if state.loading {
        let title_size = (s * 2.0).round();
        let title_lh = (title_size * 1.15).round();
        let loading_title = meta
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or("Preparing Reader view…")
            .to_owned();
        let loading_host = meta
            .url
            .as_deref()
            .map(host_from_url)
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "Live page".to_owned());
        scroll_children.push(
            div()
                .flex_none()
                .w_full()
                .max_w(px(column_max_w))
                .font_family(prose_font)
                .pb(px(18.))
                .mb(px(28.))
                .border_b_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .font_family(theme.font_sans.clone())
                        .text_size(px(theme.text_meta().max(12.)))
                        .text_color(rgb(theme.muted))
                        .child(format!("{loading_host} · Capturing rendered DOM…")),
                )
                .child(
                    div()
                        .text_size(px(title_size))
                        .line_height(px(title_lh))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.foreground))
                        .child(loading_title),
                )
                .into_any_element(),
        );
        scroll_children.push(
            div()
                .flex_none()
                .w_full()
                .max_w(px(column_max_w))
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .w(relative(0.92))
                        .h(px(14.))
                        .rounded(px(4.))
                        .bg(rgb(theme.field)),
                )
                .child(
                    div()
                        .w(relative(0.84))
                        .h(px(14.))
                        .rounded(px(4.))
                        .bg(rgb(theme.field)),
                )
                .child(
                    div()
                        .w(relative(0.68))
                        .h(px(14.))
                        .rounded(px(4.))
                        .bg(rgb(theme.field)),
                )
                .into_any_element(),
        );
    } else {
        match state.view_mode {
            ReaderViewMode::Rendered => {
                let header_pres = extract_header_presentation(&state.result.document);
                let headings_snapshot = report.headings.clone();
                let footnotes_snapshot = state.result.document.footnotes.clone();
                let page_url_snapshot = meta.url.clone();
                let shell_weak = cx.entity().downgrade();
                let link_handler: LinkClickHandler = Rc::new(move |href, window, cx| {
                    if let Some(target) = resolve_in_document_anchor(
                        &href,
                        page_url_snapshot.as_deref(),
                        &headings_snapshot,
                        &footnotes_snapshot,
                    ) {
                        let _ = shell_weak.update(cx, |shell, cx| {
                            shell.focus_tab_pane_if_split(tab_id, window, cx);
                            shell.cancel_reader_scroll_inertia();
                            match target {
                                ReaderAnchorTarget::Heading(h_idx) => {
                                    shell.select_reader_heading(h_idx, cx);
                                }
                                ReaderAnchorTarget::Footnote(fn_id) => {
                                    shell.select_reader_footnote(fn_id, cx);
                                }
                            }
                        });
                        return;
                    }
                    if let Some(page) =
                        resolve_reader_navigation_page(&href, page_url_snapshot.as_deref())
                    {
                        let _ = shell_weak.update(cx, |shell, cx| {
                            shell.focus_tab_pane_if_split(tab_id, window, cx);
                            shell.navigate_in_reader(tab_id, page, window, cx);
                        });
                    }
                });
                let copy_weak = cx.entity().downgrade();
                let copy_code_handler: CopyCodeHandler = Rc::new(move |code, _, cx| {
                    let _ = copy_weak.update(cx, |shell, cx| {
                        shell.copy_reader_code_block(code, cx);
                    });
                });

                if report.confidence == Confidence::Low {
                    scroll_children.push(
                        div()
                            .id("reader-interactive-notice")
                            .flex_none()
                            .w_full()
                            .max_w(px(column_max_w))
                            .mb(px(20.))
                            .px(px(12.))
                            .py(px(10.))
                            .rounded(px(6.))
                            .bg(rgb(theme.field))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(icon_svg(Icon::Info, 14., theme.warning))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(theme.text_meta().max(12.)))
                                            .line_height(px(18.))
                                            .text_color(rgb(theme.secondary))
                                            .child(
                                                "This page looks interactive — showing extracted content. Switch to Full or Live page for interactive controls.",
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .id("reader-low-conf-full")
                                            .role(Role::Button)
                                            .aria_label("Switch to Full")
                                            .cursor_pointer()
                                            .px(px(8.))
                                            .py(px(3.))
                                            .rounded(px(4.))
                                            .bg(rgb(theme.wash))
                                            .border_1()
                                            .border_color(rgb(theme.hairline))
                                            .text_size(px(theme.text_meta()))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(theme.foreground))
                                            .hover(|st| st.bg(rgb(theme.selection)))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.set_reader_extract_mode(ExtractMode::Full, cx);
                                            }))
                                            .child("Full"),
                                    )
                                    .child(
                                        div()
                                            .id("reader-low-conf-live")
                                            .role(Role::Button)
                                            .aria_label("Switch to Live page")
                                            .cursor_pointer()
                                            .px(px(8.))
                                            .py(px(3.))
                                            .rounded(px(4.))
                                            .bg(rgb(theme.background))
                                            .border_1()
                                            .border_color(rgb(theme.hairline))
                                            .text_size(px(theme.text_meta()))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(theme.foreground))
                                            .hover(|st| st.bg(rgb(theme.wash)))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.exit_reader_mode(window, cx);
                                            }))
                                            .child("Live page"),
                                    ),
                            )
                            .into_any_element(),
                    );
                }

                let title_size = (s * 2.0).round();
                let title_lh = (title_size * 1.15).round();
                let header_child_idx = scroll_children.len();
                scroll_children.push(
                    div()
                        .flex_none()
                        .w_full()
                        .max_w(px(column_max_w))
                        .font_family(prose_font.clone())
                        .pb(px(18.))
                        .mb(px(if story_count.is_some() { 2. } else { 22. }))
                        .border_b_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(
                            div()
                                .font_family(theme.font_sans.clone())
                                .text_size(px(theme.text_meta().max(12.)))
                                .text_color(rgb(theme.muted))
                                .child(eyebrow_meta),
                        )
                        .children(header_pres.kickers.into_iter().map(|kicker| {
                            div()
                                .font_family(theme.font_sans.clone())
                                .text_size(px((s * 0.85).round().max(12.)))
                                .text_color(rgb(theme.muted))
                                .child(kicker)
                        }))
                        .when_some(header_pres.title, |hdr, title| {
                            hdr.child(
                                div()
                                    .text_size(px(title_size))
                                    .line_height(px(title_lh))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme.foreground))
                                    .child(title),
                            )
                        })
                        .into_any_element(),
                );

                let is_private = state.is_private;
                let image_resolver = |src: &str| -> Option<ReaderImageEntry> {
                    images.get(is_private, src).cloned().or_else(|| {
                        resolve_local_fixture_figure_image(src)
                            .or_else(|| decode_data_image_uri(src))
                            .map(ReaderImageEntry::Ready)
                    })
                };

                let mut render_ctx = BlockRenderContext {
                    heading_cursor: 0,
                    inline_id: 0,
                    table_id: 0,
                    code_id: 0,
                    figure_id: 0,
                    column_max_w,
                    selected_heading: state.selected_heading,
                    selected_footnote: state.selected_footnote.as_deref(),
                    on_link_click: Some(link_handler),
                    on_copy_code: Some(copy_code_handler),
                    image_resolver: Some(&image_resolver),
                    theme,
                };

                for (block_idx, block) in state.result.document.blocks.iter().enumerate() {
                    if header_pres.skipped_kicker_blocks.contains(&block_idx) {
                        continue;
                    }
                    if header_pres.skipped_h1_block == Some(block_idx) {
                        if state.selected_heading == Some(render_ctx.heading_cursor) {
                            target_scroll_child = Some(header_child_idx);
                        }
                        render_ctx.heading_cursor = render_ctx.heading_cursor.saturating_add(1);
                        continue;
                    }
                    let heading_before = render_ctx.heading_cursor;
                    let rendered = if let Block::List { start, items, .. } = block
                        && story_count.is_some()
                    {
                        render_story_list(items, *start, s, &mut render_ctx)
                            .unwrap_or_else(|| render_block(block, s, &mut render_ctx))
                    } else {
                        render_block(block, s, &mut render_ctx)
                    };
                    let child_idx = scroll_children.len();
                    if let Some(sel) = state.selected_heading
                        && sel >= heading_before
                        && sel < render_ctx.heading_cursor
                    {
                        target_scroll_child = Some(child_idx);
                    }
                    scroll_children.push(
                        div()
                            .flex_none()
                            .w_full()
                            .max_w(px(column_max_w))
                            .font_family(prose_font.clone())
                            .child(rendered)
                            .into_any_element(),
                    );
                }

                if let Some(footnotes) =
                    render_footnotes(&state.result.document, s, &mut render_ctx)
                {
                    footnotes_scroll_child = Some(scroll_children.len());
                    scroll_children.push(
                        div()
                            .flex_none()
                            .w_full()
                            .max_w(px(column_max_w))
                            .font_family(prose_font)
                            .child(footnotes)
                            .into_any_element(),
                    );
                }
            }
            ReaderViewMode::RawMarkdown => {
                let raw_text = state.result.markdown.clone();
                let mono_size = (s - 1.5).max(12.);
                let mono_lh = (mono_size * 1.55).round();
                scroll_children.push(
                    div()
                        .flex_none()
                        .w_full()
                        .max_w(px(column_max_w))
                        .pb(px(14.))
                        .mb(px(22.))
                        .border_b_1()
                        .border_color(rgb(theme.hairline))
                        .text_size(px(theme.text_meta().max(12.)))
                        .text_color(rgb(theme.muted))
                        .child(format!("Markdown · {eyebrow_meta}"))
                        .into_any_element(),
                );
                scroll_children.push(
                    div()
                        .flex_none()
                        .w_full()
                        .max_w(px(column_max_w))
                        .font_family(theme.font_mono.clone())
                        .text_size(px(mono_size))
                        .line_height(px(mono_lh))
                        .text_color(rgb(theme.foreground))
                        .child(raw_text)
                        .into_any_element(),
                );
            }
        }
    }

    // Bottom editorial breathing spacer (`pb(96)` reliably scrollable in flex containers).
    scroll_children.push(div().h(px(96.)).flex_none().into_any_element());

    if state.selected_heading != state.last_scrolled_heading.get() {
        state.last_scrolled_heading.set(state.selected_heading);
        if let Some(child_ix) = target_scroll_child {
            state.scroll_handle.scroll_to_top_of_item(child_ix);
        }
    }

    if *state.last_scrolled_footnote.borrow() != state.selected_footnote {
        *state.last_scrolled_footnote.borrow_mut() = state.selected_footnote.clone();
        if state.selected_footnote.is_some()
            && let Some(fn_ix) = footnotes_scroll_child
        {
            state.scroll_handle.scroll_to_top_of_item(fn_ix);
        }
    }

    let scroll_shell = cx.entity().downgrade();

    div()
        .id(("reader-viewport", tid_raw))
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .bg(rgb(theme.background))
        .flex()
        .flex_col()
        .on_mouse_down(
            gpui::MouseButton::Left,
            cx.listener(move |this, _, window, cx| {
                this.cancel_reader_scroll_inertia();
                this.focus_tab_pane_if_split(tab_id, window, cx);
                this.focus_page(window, cx);
            }),
        )
        .child(reader_strip)
        .child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .id(("reader-scroll", tid_raw))
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&state.scroll_handle)
                        .on_scroll(cx.listener(|_, _, _, cx| cx.notify()))
                        .pt(px(if story_count.is_some() { 34. } else { 48. }))
                        .px(px(28.))
                        .flex()
                        .flex_col()
                        .items_center()
                        .children(scroll_children),
                )
                // Capture-phase kinetic scroll interceptor so Reader Mode shares the exact
                // `KineticScroller` physics, 40 px/line wheel step, and two-finger hold braking
                // as the live CEF browser viewport, while passing horizontal scroll through to
                // wide code blocks and tables (`overflow_x_scroll`).
                .child(
                    div().absolute().inset_0().child(
                        canvas(
                            move |bounds, window, _| {
                                window.insert_hitbox(bounds, HitboxBehavior::Normal)
                            },
                            move |_, hitbox, window, _| {
                                let shell = scroll_shell.clone();
                                window.on_mouse_event(
                                    move |event: &ScrollEvent, phase, window, cx| {
                                        if phase != DispatchPhase::Capture
                                            || !hitbox.should_handle_scroll(window)
                                        {
                                            return;
                                        }
                                        if is_predominantly_horizontal_scroll(event) {
                                            let _ = shell.update(cx, |this, _| {
                                                this.cancel_reader_scroll_inertia();
                                            });
                                            return;
                                        }
                                        let _ = shell.update(cx, |this, cx| {
                                            this.handle_reader_scroll(tab_id, event, window, cx);
                                        });
                                        cx.stop_propagation();
                                    },
                                );
                            },
                        )
                        .size_full(),
                    ),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_extracts_embedded_journal_fixture_with_headings_toc_and_view_toggle() {
        let cfg = ReaderConfig::default();
        let mut reader =
            ReaderTabState::from_source(ReaderSource::LocalFixture(Route::Journal), &cfg, true);

        assert_eq!(reader.view_mode, ReaderViewMode::Rendered);
        assert_eq!(reader.extract_mode, ExtractMode::Article);
        assert!(!reader.font_overridden);
        for family in [
            ReaderFontFamily::Serif,
            ReaderFontFamily::Mono,
            ReaderFontFamily::Sans,
        ] {
            reader.toggle_font_family();
            assert_eq!(reader.font_family, family);
            assert!(reader.font_overridden);
        }
        assert!(reader.result.report.word_count > 50);
        // Journal fixture has headings synced to About TOC ("Following the Scheldt", "A ferry on demand", "The long way back").
        assert!(
            reader
                .result
                .report
                .headings
                .iter()
                .any(|h| h.text.contains("ferry"))
        );
        assert!(reader.result.markdown.contains("Schellebelle"));

        // Ctrl+Alt+M switches Rendered <-> RawMarkdown cleanly.
        assert_eq!(reader.toggle_view_mode(), ReaderViewMode::RawMarkdown);
        assert_eq!(reader.toggle_view_mode(), ReaderViewMode::Rendered);

        // Copy as Markdown respects configured header format.
        let with_source = reader.markdown_for_copy(ReaderCopyFormat::SourceHeader);
        assert!(with_source.contains("Source:"));
        let body_only = reader.markdown_for_copy(ReaderCopyFormat::Body);
        assert!(!body_only.starts_with("---\n"));

        // Typography size clamps cleanly between 12 and 28 px.
        assert_eq!(reader.adjust_font_size(2.0), 18.0);
        assert_eq!(reader.adjust_font_size(100.0), READER_MAX_FONT_SIZE);
        assert_eq!(reader.adjust_font_size(-100.0), READER_MIN_FONT_SIZE);
    }

    #[test]
    fn markdown_parser_builds_typed_ast_with_frontmatter_headings_alerts_tables_and_code() {
        let md = r#"---
title: "Zero-Copy DMA-BUF Composition"
url: "https://wayland.freedesktop.org/notes/dmabuf"
author: "Elena Lindqvist"
---

# Zero-Copy DMA-BUF Composition

Intro paragraph with **bold**, *italic*, and `vkImportMemoryFdKHR`.

> [!NOTE]
> Single-plane BGRA8 modifiers must match on both producer and consumer.

## Pipeline Stages

- [x] Allocate DMA-BUF
- [ ] Sync timeline semaphore

| Stage | Budget |
| --- | ---: |
| Extract | 15 ms |

```rust
fn import_plane() -> bool { true }
```
"#;
        let res = parse_markdown_to_extract_result(md, "Fallback", None);
        assert_eq!(
            res.document.metadata.title.as_deref(),
            Some("Zero-Copy DMA-BUF Composition")
        );
        assert_eq!(
            res.document.metadata.author.as_deref(),
            Some("Elena Lindqvist")
        );
        assert_eq!(res.report.headings.len(), 2);
        assert_eq!(res.report.headings[1].text, "Pipeline Stages");
        assert!(res.document.blocks.iter().any(|b| matches!(
            b,
            Block::Alert {
                kind: AlertKind::Note,
                ..
            }
        )));
        assert!(
            res.document
                .blocks
                .iter()
                .any(|b| matches!(b, Block::Table { rows, .. } if rows.len() == 1))
        );
        assert!(res.document.blocks.iter().any(|b| matches!(
            b,
            Block::CodeBlock { language: Some(l), .. } if l == "rust"
        )));
    }

    #[test]
    fn reader_deduplicates_h1_lifts_kicker_and_flattens_rich_inlines_cleanly() {
        let cfg = ReaderConfig::default();
        let reader =
            ReaderTabState::from_source(ReaderSource::LocalFixture(Route::Journal), &cfg, true);
        let header = extract_header_presentation(&reader.result.document);
        assert_eq!(header.title.as_deref(), Some("Following the Scheldt"));
        assert!(
            header.skipped_h1_block.is_some(),
            "journal H1 within first 3 blocks should be deduplicated"
        );
        assert!(
            header.kickers.iter().any(|k| k.contains("Field journal")),
            "preceding kicker paragraph should lift above title: {:?}",
            header.kickers
        );

        let eyebrow =
            format_reader_eyebrow(&reader.result.document.metadata, &reader.result.report);
        assert!(eyebrow.contains("min read"));
        assert!(!eyebrow.contains("adapter:"));

        let theme = Theme::default();
        let inlines = parse_inline_markdown(
            "See **bold**, *italic*, `code_fn`, ~~old~~, and [docs](https://example.com/docs).",
        );
        let flat = flatten_inlines(&inlines, &theme);
        assert_eq!(flat.text, "See bold, italic, code_fn, old, and docs.");
        assert_eq!(flat.links.len(), 1);
        assert_eq!(&flat.text[flat.links[0].0.clone()], "docs");
        assert_eq!(flat.links[0].1, "https://example.com/docs");
        assert_eq!(flat.font_overrides.len(), 1);
        assert_eq!(&flat.text[flat.font_overrides[0].0.clone()], "code_fn");
        assert_eq!(flat.font_overrides[0].1, theme.font_mono);
        // Highlights must be strictly sorted, non-overlapping, and keep italic in foreground.
        for pair in flat.highlights.windows(2) {
            assert!(pair[0].0.end <= pair[1].0.start);
        }
        let italic_hl = flat
            .highlights
            .iter()
            .find(|(r, _)| &flat.text[r.clone()] == "italic")
            .expect("italic highlight");
        assert_eq!(italic_hl.1.font_style, Some(FontStyle::Italic));
        assert_eq!(italic_hl.1.color, None);
    }

    #[test]
    fn auto_reader_ignores_dismissed_or_mismatched_results() {
        let mut manager = ReaderSnapshotManager::new();
        let vid = ViewId::new(1);
        let tab_id = TabId::from_ulid(omasium_core::Ulid::from_u128(10));
        let url = "https://news.ycombinator.com/";
        for cancel in [true, false] {
            let id =
                manager.begin_request(vid, url.into(), PendingSnapshotIntent::Automatic { tab_id });
            if cancel {
                manager.cancel_reader_for_tab(tab_id);
            }
            let returned = if cancel {
                url
            } else {
                "https://news.ycombinator.com/login"
            };
            let response = manager.accept_response(
                vid,
                id,
                Some(url),
                returned.into(),
                String::new(),
                "<p>old</p>".into(),
                None,
                false,
                None,
            );
            assert_eq!(response, SnapshotResolution::Stale);
            assert_eq!(manager.cached_count(), 0);
        }
    }

    #[test]
    fn snapshot_manager_caches_hits_rejects_stale_navigations_and_bounds_lru() {
        let mut mgr = ReaderSnapshotManager::new();
        let v1 = ViewId::new(1);
        let tab1 = TabId::from_ulid(omasium_core::Ulid::from_u128(10));

        // Request 1 succeeds and populates the cache.
        let req1 = mgr.begin_request(
            v1,
            "https://en.wikipedia.org/wiki/Rust".into(),
            PendingSnapshotIntent::EnterReader {
                tab_id: tab1,
                target_view_mode: ReaderViewMode::Rendered,
            },
        );
        let res = mgr.accept_response(
            v1,
            req1,
            Some("https://en.wikipedia.org/wiki/Rust#History"),
            "https://en.wikipedia.org/wiki/Rust".into(),
            "Rust - Wikipedia".into(),
            "<html><body><article><h1>Rust</h1><p>Memory safe.</p></article></body></html>".into(),
            Some("<p>Memory safe.</p>".into()),
            false,
            None,
        );
        assert!(matches!(res, SnapshotResolution::Ready { .. }));

        // Cache hits on same URL even with a different `#fragment` (0 ms re-extract!).
        let cached = mgr
            .lookup_cached(v1, "https://en.wikipedia.org/wiki/Rust#Syntax")
            .expect("cached snapshot should hit ignoring fragment");
        assert_eq!(cached.title, "Rust - Wikipedia");
        assert_eq!(
            cached.selection_html.as_deref(),
            Some("<p>Memory safe.</p>")
        );

        // Different path misses cache.
        assert!(
            mgr.lookup_cached(v1, "https://en.wikipedia.org/wiki/Wayland")
                .is_none()
        );

        // Navigating away invalidates cache and rejects in-flight snapshot for old URL/generation.
        let req2 = mgr.begin_request(
            v1,
            "https://en.wikipedia.org/wiki/Rust".into(),
            PendingSnapshotIntent::EnterReader {
                tab_id: tab1,
                target_view_mode: ReaderViewMode::Rendered,
            },
        );
        mgr.invalidate_view(v1);
        assert!(
            mgr.lookup_cached(v1, "https://en.wikipedia.org/wiki/Rust")
                .is_none()
        );
        let stale = mgr.accept_response(
            v1,
            req2,
            Some("https://en.wikipedia.org/wiki/Wayland"),
            "https://en.wikipedia.org/wiki/Rust".into(),
            "Rust".into(),
            "<html><body>stale</body></html>".into(),
            None,
            false,
            None,
        );
        assert_eq!(stale, SnapshotResolution::Stale);

        // Error response triggers clean Fallback resolution rather than Stale.
        let req3 = mgr.begin_request(
            v1,
            "https://example.com/app".into(),
            PendingSnapshotIntent::CopyMarkdown {
                tab_id: tab1,
                copy_format: ReaderCopyFormat::SourceHeader,
            },
        );
        let fb = mgr.accept_response(
            v1,
            req3,
            Some("https://example.com/app"),
            "https://example.com/app".into(),
            String::new(),
            String::new(),
            None,
            false,
            Some("timed out".into()),
        );
        assert!(
            matches!(fb, SnapshotResolution::Fallback { ref error, .. } if error == "timed out")
        );

        // LRU cache caps at MAX_CACHED_DOM_SNAPSHOTS.
        for i in 1..=(MAX_CACHED_DOM_SNAPSHOTS as u64 + 4) {
            mgr.store_cached(
                ViewId::new(100 + i),
                CachedDomSnapshot {
                    url: format!("https://site-{i}.example/"),
                    title: format!("Site {i}"),
                    html: "<p>ok</p>".into(),
                    selection_html: None,
                    truncated: false,
                },
            );
        }
        assert_eq!(mgr.cached_count(), MAX_CACHED_DOM_SNAPSHOTS);
    }

    #[test]
    fn reader_loading_state_selection_scope_and_low_confidence_interactive_notice() {
        let cfg = ReaderConfig::default();
        let mut reader = ReaderTabState::loading_live(
            "https://nomad.watch/".into(),
            "Nomad Watch".into(),
            ReaderViewMode::Rendered,
            &cfg,
            false,
            7,
        );
        assert!(reader.loading);
        assert_eq!(reader.pending_request_id, Some(7));

        // Applying an interactive SPA dashboard snapshot yields Confidence::Low (driving the inline notice banner).
        let spa_html = r#"<!doctype html><html><head><title>Nomad Watch</title></head><body>
            <header><nav><a href="/map">Map</a><a href="/saved">Saved</a></nav></header>
            <main><div class="toolbar"><button>Filter</button><button>Sort</button></div>
            <p>Live dashboard.</p></main></body></html>"#;
        reader.apply_live_snapshot(
            CachedDomSnapshot {
                url: "https://nomad.watch/".into(),
                title: "Nomad Watch".into(),
                html: spa_html.into(),
                selection_html: Some("<p>Selected dashboard note.</p>".into()),
                truncated: false,
            },
            &cfg,
            true,
        );
        assert!(!reader.loading);
        assert!(reader.cef_hidden);
        assert_eq!(reader.result.report.confidence, Confidence::Low);
        assert!(reader.has_selection());

        // Switching to Selection mode extracts the captured selection_html cleanly in 0 ms.
        reader.set_extract_mode(ExtractMode::Selection, &cfg);
        assert_eq!(reader.extract_mode, ExtractMode::Selection);
        assert!(reader.result.markdown.contains("Selected dashboard note."));

        // Switching to Full mode recovers the full document without re-querying CEF.
        reader.set_extract_mode(ExtractMode::Full, &cfg);
        assert_eq!(reader.extract_mode, ExtractMode::Full);
        assert!(reader.result.markdown.contains("Live dashboard."));
    }

    #[test]
    fn reader_figure_images_decode_journal_svg_data_uris_and_enforce_lru_and_privacy() {
        // 1. `omasium://journal/` exposes a real `Block::Figure` referencing its inline SVG illustration.
        let cfg = ReaderConfig::default();
        let journal =
            ReaderTabState::from_source(ReaderSource::LocalFixture(Route::Journal), &cfg, true);
        let fig_urls = collect_figure_urls(&journal.result.document);
        assert!(
            fig_urls.iter().any(|u| u == JOURNAL_INLINE_FIGURE_URI),
            "expected journal fixture to emit inline SVG figure: {fig_urls:?}"
        );
        let svg_decoded = resolve_local_fixture_figure_image(JOURNAL_INLINE_FIGURE_URI)
            .expect("journal SVG figure must decode cleanly");
        assert_eq!(svg_decoded.image.format(), ImageFormat::Svg);
        assert_eq!((svg_decoded.width, svg_decoded.height), (800, 254));
        let (disp_w, disp_h) = compute_figure_display_size(800, 254, 680.0, true);
        assert_eq!(disp_w, 680.0);
        assert!((disp_h - 216.0).abs() <= 1.0);

        // 2. `data:image/png;base64,...` decodes with intrinsic IHDR dimensions and clamps without upscaling.
        // Minimal valid 1x1 PNG header + IHDR chunk (24+ bytes).
        let png_bytes: Vec<u8> = vec![
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, // PNG signature
            0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R', // IHDR length + type
            0x00, 0x00, 0x01, 0x40, // width = 320
            0x00, 0x00, 0x00, 0xf0, // height = 240
            0x08, 0x06, 0x00, 0x00, 0x00,
        ];
        let data_uri = format!(
            "data:image/png;base64,{}",
            super::super::host_protocol::base64_encode(&png_bytes)
        );
        let decoded_png = decode_data_image_uri(&data_uri).expect("data URI PNG must decode");
        assert_eq!(decoded_png.image.format(), ImageFormat::Png);
        assert_eq!((decoded_png.width, decoded_png.height), (320, 240));
        assert_eq!(
            compute_figure_display_size(320, 240, 680.0, false),
            (320.0, 240.0)
        );
        assert_eq!(
            compute_figure_display_size(1600, 800, 680.0, false),
            (680.0, 340.0)
        );
        assert!(decode_data_image_uri("data:text/html,<script>alert(1)</script>").is_none());

        // 3. ReaderImageCache enforces 32-entry LRU cap and Private window isolation.
        let mut cache = ReaderImageCache::new();
        for i in 0..(MAX_READER_IMAGE_CACHE_ENTRIES + 6) {
            cache.insert_ready(
                false,
                format!("https://img.example.com/{i}.png"),
                decoded_png.clone(),
            );
        }
        assert_eq!(cache.len(), MAX_READER_IMAGE_CACHE_ENTRIES);
        assert!(cache.total_bytes() > 0);
        assert!(cache.get(false, "https://img.example.com/0.png").is_none());

        cache.insert_ready(
            true,
            "https://private.example.com/secret.png".into(),
            decoded_png,
        );
        assert!(
            cache
                .get(false, "https://private.example.com/secret.png")
                .is_none(),
            "private image must never leak to non-private namespace"
        );
        assert!(
            cache
                .get(true, "https://private.example.com/secret.png")
                .is_some()
        );
        cache.clear_private();
        assert!(
            cache
                .get(true, "https://private.example.com/secret.png")
                .is_none()
        );
    }

    #[test]
    fn wikipedia_tables_superscript_footnotes_and_same_doc_anchors_resolve_cleanly() {
        let wiki_html = r##"<!doctype html>
        <html lang="en"><head><title>Rust (programming language) - Wikipedia</title></head>
        <body class="mediawiki">
          <div id="mw-content-text"><div class="mw-parser-output">
            <h1>Rust (programming language)</h1>
            <table class="infobox vevent">
              <tr><th>Paradigm</th><td>Multi-paradigm</td></tr>
              <tr><th>Designed by</th><td>Graydon Hoare</td></tr>
            </table>
            <p>Rust guarantees memory safety<sup id="cite_ref-1" class="reference"><a href="#cite_note-1">[1]</a></sup> and see <a href="#Memory_safety">Memory safety</a>.</p>
            <h2><span class="mw-headline" id="Memory_safety">Memory safety</span></h2>
            <table class="wikitable">
              <thead><tr><th>Feature</th><th>Rust</th><th>C</th><th>Go</th></tr></thead>
              <tbody>
                <tr><td>Borrow checker</td><td>Yes</td><td>No</td><td>No</td></tr>
                <tr><td>Garbage collector</td><td>No</td><td>No</td><td>Yes</td></tr>
              </tbody>
            </table>
            <div class="reflist"><ol class="references">
              <li id="cite_note-1">The Rust Programming Language book.</li>
            </ol></div>
          </div></div>
        </body></html>"##;

        let cfg = ReaderConfig::default();
        let reader = ReaderTabState::from_source(
            ReaderSource::LiveHtml {
                url: "https://en.wikipedia.org/wiki/Rust_(programming_language)".into(),
                title: "Rust (programming language) - Wikipedia".into(),
                html: wiki_html.into(),
                selection_html: None,
            },
            &cfg,
            true,
        );

        assert_eq!(reader.result.report.adapter, AdapterKind::Wikipedia);
        assert!(
            reader
                .result
                .document
                .blocks
                .iter()
                .any(|b| matches!(b, Block::Table { rows, .. } if rows.len() >= 2)),
            "expected wikitable/infobox tables to extract"
        );
        assert_eq!(reader.result.document.footnotes.len(), 1);
        assert_eq!(reader.result.document.footnotes[0].id, "1");

        // Inline FootnoteRef formats as superscript and attaches a clickable internal footnote link.
        let theme = Theme::default();
        let flat = flatten_inlines(
            &[
                Inline::Text("Memory safety".into()),
                Inline::FootnoteRef("1".into()),
            ],
            &theme,
        );
        assert_eq!(flat.text, "Memory safety[\u{00B9}]");
        assert_eq!(flat.links.len(), 1);
        assert_eq!(flat.links[0].1, "#omasium-footnote-1");

        // Both bare `#fragment` and same-document resolved URLs jump to footnotes or headings.
        let page_url = Some("https://en.wikipedia.org/wiki/Rust_(programming_language)");
        assert_eq!(
            resolve_in_document_anchor(
                "#cite_note-1",
                page_url,
                &reader.result.report.headings,
                &reader.result.document.footnotes,
            ),
            Some(ReaderAnchorTarget::Footnote("1".into()))
        );
        assert_eq!(
            resolve_in_document_anchor(
                "https://en.wikipedia.org/wiki/Rust_(programming_language)#Memory_safety",
                page_url,
                &reader.result.report.headings,
                &reader.result.document.footnotes,
            ),
            Some(ReaderAnchorTarget::Heading(
                reader
                    .result
                    .report
                    .headings
                    .iter()
                    .position(|h| h.text == "Memory safety")
                    .expect("Memory safety heading")
            ))
        );
        // External links do NOT match in-document anchor jumps.
        assert_eq!(
            resolve_in_document_anchor(
                "https://en.wikipedia.org/wiki/C_(programming_language)#Memory_safety",
                page_url,
                &reader.result.report.headings,
                &reader.result.document.footnotes,
            ),
            None
        );
    }

    #[test]
    fn resolve_reader_navigation_page_resolves_relative_and_blocks_unsafe_schemes() {
        let base = Some("https://en.wikipedia.org/wiki/Rust_(programming_language)");
        assert_eq!(
            resolve_reader_navigation_page("/wiki/Cargo_(software)", base)
                .map(|p| p.address().to_owned()),
            Some("https://en.wikipedia.org/wiki/Cargo_(software)".to_owned())
        );
        assert_eq!(
            resolve_reader_navigation_page("//docs.rs/tokio", base).map(|p| p.address().to_owned()),
            Some("https://docs.rs/tokio".to_owned())
        );
        assert_eq!(
            resolve_reader_navigation_page("Memory_safety", base).map(|p| p.address().to_owned()),
            Some("https://en.wikipedia.org/wiki/Memory_safety".to_owned())
        );
        assert_eq!(
            resolve_reader_navigation_page("https://news.ycombinator.com/item?id=1", base)
                .map(|p| p.address().to_owned()),
            Some("https://news.ycombinator.com/item?id=1".to_owned())
        );
        assert_eq!(
            resolve_reader_navigation_page("omasium://journal/", base)
                .map(|p| p.address().to_owned()),
            Some("omasium://journal/".to_owned())
        );
        assert!(resolve_reader_navigation_page("javascript:alert(1)", base).is_none());
        assert!(resolve_reader_navigation_page("data:text/html,hi", base).is_none());
        assert!(resolve_reader_navigation_page("mailto:test@example.com", base).is_none());
        assert!(resolve_reader_navigation_page("#section", base).is_none());
    }

    #[test]
    fn horizontal_scroll_classifier_preserves_vertical_and_hold_braking() {
        let vert = ScrollEvent {
            delta: ScrollDelta::Pixels(point(px(2.0), px(-18.0))),
            ..Default::default()
        };
        assert!(!is_predominantly_horizontal_scroll(&vert));

        let hold_brake = ScrollEvent {
            delta: ScrollDelta::Pixels(point(px(0.0), px(0.0))),
            touch_phase: gpui::TouchPhase::Started,
            ..Default::default()
        };
        assert!(!is_predominantly_horizontal_scroll(&hold_brake));

        let horiz = ScrollEvent {
            delta: ScrollDelta::Pixels(point(px(-24.0), px(-3.0))),
            ..Default::default()
        };
        assert!(is_predominantly_horizontal_scroll(&horiz));
    }
}

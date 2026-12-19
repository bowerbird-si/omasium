//! Native GPUI Reader Mode, figure cache, and Reading List handlers (`Wave D2`).

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{ClipboardItem, Context, ScrollDelta, ScrollEvent, Window};
use omasium::pointer::{KineticNext, KineticWheelEvent};
use omasium_core::{TabId, Ulid};
use omasium_engine::ViewId;
use omasium_extract::ExtractMode;
use omasium_library::{SaveReadingRequest, expand_tilde};
use omasium_notes::expand_notes_dir;
use omasium_store::{ReadingItemRecord, ReadingStatus};

use crate::shell;
use crate::shell::cef_engine::Page;
use crate::shell::host_protocol::{
    MAX_READER_IMAGE_BYTES, base64_decode, validate_reader_image_url,
};
use crate::shell::origin::{canonical_url, host_from_url, tab_display_label};
use crate::shell::reader_view::{
    CachedDomSnapshot, PendingReaderNavigation, PendingSnapshotIntent, READER_LINE_SCROLL_PX,
    ReaderImageEntry, ReaderSource, ReaderTabState, ReaderViewMode, SnapshotResolution,
    apply_reader_vertical_scroll_delta, collect_figure_urls, decode_data_image_uri,
    decode_reader_image_bytes, embedded_fixture_html, format_copy_markdown, html_from_a11y_tree,
    resolve_local_fixture_figure_image, save_article_to_reading_list_file,
};
use crate::shell::views::OverlayKind;
use crate::web::{self, TabSurface};
use crate::{PendingReaderImageRequest, Shell, format_date_prefix};

impl Shell {
    // -------------------------------------------------------------------------
    // Native GPUI Reader Mode (`Ctrl+Alt+R` / `Ctrl+Alt+M` / `Ctrl+Shift+M`)
    // -------------------------------------------------------------------------

    pub(crate) fn is_active_tab_in_reader(&self) -> bool {
        self.controller
            .active_tab_id()
            .is_some_and(|tid| self.reader_tabs.contains_key(&tid))
    }

    pub(crate) fn active_reader_state(&self) -> Option<&ReaderTabState> {
        let tid = self.controller.active_tab_id()?;
        self.reader_tabs.get(&tid)
    }

    pub(crate) fn tab_url_and_title_for_reader(
        &self,
        tab_id: TabId,
        view_id: Option<ViewId>,
    ) -> (String, String) {
        let tab = self.controller.tab(tab_id);
        let url = tab
            .map(|t| t.current_url.clone())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| self.committed_address().to_owned());
        let title = view_id
            .and_then(|vid| self.views.get(&vid))
            .filter(|v| !v.title.is_empty())
            .map(|v| v.title.clone())
            .or_else(|| tab.map(|t| t.title.clone()).filter(|t| !t.is_empty()))
            .unwrap_or_else(|| tab_display_label("", &url));
        (url, title)
    }

    /// Emergency fallback HTML builder (used ONLY for non-`http(s)` tabs, when
    /// `omasium-cef` is unavailable, or if a live CEF DOM snapshot errors/times out).
    pub(crate) fn build_fallback_reader_source_for_tab(
        &self,
        tab_id: TabId,
        view_id: Option<ViewId>,
    ) -> ReaderSource {
        let page = self
            .controller
            .tab(tab_id)
            .map(|t| Page::from_stored_url(&t.current_url))
            .unwrap_or_else(|| self.controller.active_page());
        let (url, title) = self.tab_url_and_title_for_reader(tab_id, view_id);

        if let Page::Web(ref route) = page
            && embedded_fixture_html(route).is_some()
        {
            return ReaderSource::LocalFixture(route.clone());
        }

        let html = if let Some(a11y) = view_id
            .and_then(|vid| self.views.get(&vid))
            .map(TabSurface::a11y_state)
            .or_else(|| self.active_a11y_state())
        {
            html_from_a11y_tree(&title, &url, a11y)
        } else {
            format!(
                "<!doctype html><html><head><title>{title}</title></head><body><article><h1>{title}</h1><p>Address: {url}</p></article></body></html>"
            )
        };
        ReaderSource::LiveHtml {
            url,
            title,
            html,
            selection_html: None,
        }
    }

    pub(crate) fn build_reader_source_for_active_tab(&self) -> ReaderSource {
        let Some(tab_id) = self.controller.active_tab_id() else {
            let page = self.controller.active_page();
            let url = self.committed_address().to_owned();
            let title = page.default_title().to_owned();
            return ReaderSource::LiveHtml {
                url,
                title,
                html: String::new(),
                selection_html: None,
            };
        };
        let active_vid = self.controller.active_view_id();
        self.build_fallback_reader_source_for_tab(tab_id, active_vid)
    }

    pub(crate) fn is_live_http_url(url: &str) -> bool {
        url.starts_with("http://") || url.starts_with("https://")
    }

    pub(crate) fn invalidate_reader_snapshot_for_view(&mut self, view_id: ViewId) {
        self.reader_snapshots.invalidate_view(view_id);
        self.pending_reader_images
            .retain(|_, req| req.view_id != view_id);
    }

    pub(crate) fn remove_reader_state_for_view(&mut self, view_id: ViewId) {
        self.reader_snapshots.remove_view(view_id);
        self.pending_reader_images
            .retain(|_, req| req.view_id != view_id);
        if !self.controller.any_private_tabs_open() {
            self.reader_images.clear_private();
        }
    }

    pub(crate) fn request_reader_figures_for_tab(
        &mut self,
        tab_id: TabId,
        view_id: Option<ViewId>,
    ) {
        let Some((urls, is_private)) = self
            .reader_tabs
            .get(&tab_id)
            .filter(|r| !r.loading)
            .map(|r| (collect_figure_urls(&r.result.document), r.is_private))
        else {
            return;
        };

        for url in urls {
            if matches!(
                self.reader_images.get(is_private, &url),
                Some(ReaderImageEntry::Ready(_) | ReaderImageEntry::Loading)
            ) {
                continue;
            }
            if let Some(local) =
                resolve_local_fixture_figure_image(&url).or_else(|| decode_data_image_uri(&url))
            {
                self.reader_images.insert_ready(is_private, url, local);
                continue;
            }
            if validate_reader_image_url(&url).is_err() {
                continue;
            }
            let (Some(vid), Some(host)) = (view_id, self.host.as_ref()) else {
                continue;
            };
            self.next_reader_image_req_id = self.next_reader_image_req_id.saturating_add(1).max(1);
            let req_id = self.next_reader_image_req_id;
            self.reader_images.mark_loading(is_private, url.clone());
            self.pending_reader_images.insert(
                req_id,
                PendingReaderImageRequest {
                    view_id: vid,
                    is_private,
                    url: url.clone(),
                },
            );
            host.fetch_reader_image(vid, req_id, url);
        }
    }

    pub(crate) fn enter_reader_mode_with_view(
        &mut self,
        target_view_mode: ReaderViewMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_id) = self.controller.active_tab_id() else {
            return;
        };
        let is_private = self.controller.active_tab().is_some_and(|t| t.is_private);
        let active_vid = self.controller.active_view_id();
        let page = self.controller.active_page();
        let (url, title) = self.tab_url_and_title_for_reader(tab_id, active_vid);

        // 1. Local compiled `omasium://` fixture pages extract synchronously with zero IPC.
        if let Page::Web(ref route) = page
            && embedded_fixture_html(route).is_some()
        {
            let cef_hidden = active_vid.is_some();
            if let Some(vid) = active_vid {
                self.suspend_page_interaction(window, cx);
                self.set_cef_view_hidden_for_reader(vid, true, window);
            }
            let mut reader_state = ReaderTabState::from_source(
                ReaderSource::LocalFixture(route.clone()),
                &self.config_manager.config().reader,
                cef_hidden,
            );
            reader_state.view_mode = target_view_mode;
            reader_state.is_private = is_private;
            self.reader_tabs.insert(tab_id, reader_state);
            self.request_reader_figures_for_tab(tab_id, active_vid);
            self.focus_page(window, cx);
            cx.notify();
            return;
        }

        // 2. Live `http(s)` pages with an active CEF helper: check cached DOM snapshot first,
        //    otherwise request `HostCommand::ExtractDomSnapshot` via CDP `Runtime.evaluate`.
        if Self::is_live_http_url(&url)
            && let Some(vid) = active_vid
            && self.host.is_some()
        {
            if let Some(cached) = self.reader_snapshots.lookup_cached(vid, &url) {
                self.suspend_page_interaction(window, cx);
                self.set_cef_view_hidden_for_reader(vid, true, window);
                let mut reader_state = ReaderTabState::from_source(
                    ReaderSource::LiveHtml {
                        url: cached.url,
                        title: cached.title,
                        html: cached.html,
                        selection_html: cached.selection_html,
                    },
                    &self.config_manager.config().reader,
                    true,
                );
                reader_state.view_mode = target_view_mode;
                reader_state.snapshot_truncated = cached.truncated;
                reader_state.is_private = is_private;
                self.reader_tabs.insert(tab_id, reader_state);
                self.request_reader_figures_for_tab(tab_id, Some(vid));
                self.focus_page(window, cx);
                cx.notify();
                return;
            }

            let request_id = self.reader_snapshots.begin_request(
                vid,
                url.clone(),
                PendingSnapshotIntent::EnterReader {
                    tab_id,
                    target_view_mode,
                },
            );
            self.suspend_page_interaction(window, cx);
            let loading_state = ReaderTabState::loading_live(
                url,
                title,
                target_view_mode,
                &self.config_manager.config().reader,
                is_private,
                request_id,
            );
            self.reader_tabs.insert(tab_id, loading_state);
            if let Some(host) = &self.host {
                host.extract_dom_snapshot(vid, request_id);
            }
            self.schedule_dom_snapshot_timeout(request_id, Some(window), cx);
            self.focus_page(window, cx);
            cx.notify();
            return;
        }

        // 3. Native pages or unavailable CEF host fallback.
        let source = self.build_reader_source_for_active_tab();
        let cef_hidden = active_vid.is_some();
        if let Some(vid) = active_vid {
            self.suspend_page_interaction(window, cx);
            self.set_cef_view_hidden_for_reader(vid, true, window);
        }
        let mut reader_state =
            ReaderTabState::from_source(source, &self.config_manager.config().reader, cef_hidden);
        reader_state.view_mode = target_view_mode;
        reader_state.is_private = is_private;
        self.reader_tabs.insert(tab_id, reader_state);
        self.request_reader_figures_for_tab(tab_id, active_vid);
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn schedule_dom_snapshot_timeout(
        &mut self,
        request_id: u64,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let task = if let Some(window) = window {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(3_500))
                    .await;
                let _ = this.update_in(cx, |shell, window, cx| {
                    shell.handle_dom_snapshot_timeout(request_id, Some(window), cx);
                });
            })
        } else {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(3_500))
                    .await;
                let _ = this.update(cx, |shell, cx| {
                    shell.handle_dom_snapshot_timeout(request_id, None, cx);
                });
            })
        };
        self.reader_snapshot_timeouts.insert(request_id, task);
    }

    pub(crate) fn handle_dom_snapshot_timeout(
        &mut self,
        request_id: u64,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.reader_snapshot_timeouts.remove(&request_id);
        let Some(request) = self.reader_snapshots.expire_request(request_id) else {
            return;
        };
        eprintln!("omasium: live DOM snapshot timed out in GPUI; using AX fallback");
        self.complete_snapshot_fallback(request, window, cx);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_dom_snapshot_ready(
        &mut self,
        view_id: ViewId,
        request_id: u64,
        url: String,
        title: String,
        html: String,
        selection_html: Option<String>,
        truncated: bool,
        error: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reader_snapshot_timeouts.remove(&request_id);
        let current_url = self
            .controller
            .tab_by_view(view_id)
            .map(|t| t.current_url.clone());

        match self.reader_snapshots.accept_response(
            view_id,
            request_id,
            current_url.as_deref(),
            url,
            title,
            html,
            selection_html,
            truncated,
            error,
        ) {
            SnapshotResolution::Stale => {}
            SnapshotResolution::Ready { request, snapshot } => {
                self.complete_snapshot_ready(request, snapshot, Some(window), cx);
            }
            SnapshotResolution::Fallback { request, error } => {
                eprintln!("omasium: live DOM snapshot failed ({error}); using AX fallback");
                self.complete_snapshot_fallback(request, Some(window), cx);
            }
        }
    }

    pub(crate) fn complete_snapshot_ready(
        &mut self,
        request: shell::reader_view::PendingDomSnapshotRequest,
        snapshot: CachedDomSnapshot,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        match request.intent {
            PendingSnapshotIntent::EnterReader {
                tab_id,
                target_view_mode,
            } => {
                if !self.reader_tabs.contains_key(&tab_id) {
                    return;
                }
                let mut cef_hidden = self.reader_tabs.get(&tab_id).is_some_and(|r| r.cef_hidden);
                if !cef_hidden && let Some(window) = window {
                    self.set_cef_view_hidden_for_reader(request.view_id, true, window);
                    cef_hidden = true;
                }
                let reader_cfg = self.config_manager.config().reader.clone();
                if let Some(reader) = self.reader_tabs.get_mut(&tab_id) {
                    reader.apply_live_snapshot(snapshot, &reader_cfg, cef_hidden);
                    reader.view_mode = target_view_mode;
                }
                self.request_reader_figures_for_tab(tab_id, Some(request.view_id));
                cx.notify();
            }
            PendingSnapshotIntent::CopyMarkdown { copy_format, .. } => {
                let source = ReaderSource::LiveHtml {
                    url: snapshot.url,
                    title: snapshot.title,
                    html: snapshot.html,
                    selection_html: snapshot.selection_html,
                };
                let reader_cfg = self.config_manager.config().reader.clone();
                let mut tmp = ReaderTabState::from_source(source, &reader_cfg, false);
                if tmp.has_selection() {
                    tmp.set_extract_mode(ExtractMode::Selection, &reader_cfg);
                }
                let markdown = format_copy_markdown(&tmp.result.document, copy_format);
                let words = tmp.result.report.word_count;
                cx.write_to_clipboard(ClipboardItem::new_string(markdown));
                self.show_toast_bg(format!("Copied Markdown · {words} words"), cx);
            }
            PendingSnapshotIntent::SaveToReadingList {
                explicit_private_consent,
                ..
            } => {
                let source = ReaderSource::LiveHtml {
                    url: snapshot.url,
                    title: snapshot.title,
                    html: snapshot.html,
                    selection_html: snapshot.selection_html,
                };
                let result = ReaderTabState::from_source(
                    source,
                    &self.config_manager.config().reader,
                    false,
                )
                .result;
                if let Some(window) = window {
                    self.persist_reading_list_extract_result(
                        result,
                        explicit_private_consent,
                        window,
                        cx,
                    );
                }
            }
        }
    }

    pub(crate) fn complete_snapshot_fallback(
        &mut self,
        request: shell::reader_view::PendingDomSnapshotRequest,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let (tab_id, fallback_view_mode) = match request.intent {
            PendingSnapshotIntent::EnterReader {
                tab_id,
                target_view_mode,
            } => (tab_id, Some(target_view_mode)),
            PendingSnapshotIntent::CopyMarkdown { tab_id, .. }
            | PendingSnapshotIntent::SaveToReadingList { tab_id, .. } => (tab_id, None),
        };
        let source = self.build_fallback_reader_source_for_tab(tab_id, Some(request.view_id));
        match request.intent {
            PendingSnapshotIntent::EnterReader { tab_id, .. } => {
                if !self.reader_tabs.contains_key(&tab_id) {
                    return;
                }
                let mut cef_hidden = self.reader_tabs.get(&tab_id).is_some_and(|r| r.cef_hidden);
                if !cef_hidden && let Some(window) = window {
                    self.set_cef_view_hidden_for_reader(request.view_id, true, window);
                    cef_hidden = true;
                }
                let reader_cfg = self.config_manager.config().reader.clone();
                if let ReaderSource::LiveHtml {
                    url,
                    title,
                    html,
                    selection_html,
                } = source
                    && let Some(reader) = self.reader_tabs.get_mut(&tab_id)
                {
                    reader.apply_live_snapshot(
                        CachedDomSnapshot {
                            url,
                            title,
                            html,
                            selection_html,
                            truncated: false,
                        },
                        &reader_cfg,
                        cef_hidden,
                    );
                    if let Some(vm) = fallback_view_mode {
                        reader.view_mode = vm;
                    }
                }
                cx.notify();
            }
            PendingSnapshotIntent::CopyMarkdown { copy_format, .. } => {
                let tmp = ReaderTabState::from_source(
                    source,
                    &self.config_manager.config().reader,
                    false,
                );
                let markdown = format_copy_markdown(&tmp.result.document, copy_format);
                let words = tmp.result.report.word_count;
                cx.write_to_clipboard(ClipboardItem::new_string(markdown));
                self.show_toast_bg(format!("Copied Markdown · {words} words"), cx);
            }
            PendingSnapshotIntent::SaveToReadingList {
                explicit_private_consent,
                ..
            } => {
                let result = ReaderTabState::from_source(
                    source,
                    &self.config_manager.config().reader,
                    false,
                )
                .result;
                if let Some(window) = window {
                    self.persist_reading_list_extract_result(
                        result,
                        explicit_private_consent,
                        window,
                        cx,
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_reader_image_ready(
        &mut self,
        view_id: ViewId,
        request_id: u64,
        url: String,
        mime_type: String,
        data_b64: String,
        width: u32,
        height: u32,
        error: Option<String>,
    ) -> bool {
        let Some(pending) = self.pending_reader_images.remove(&request_id) else {
            return false;
        };
        if pending.view_id != view_id {
            return false;
        }
        let target_url = if pending.url.is_empty() {
            url
        } else {
            pending.url
        };
        if let Some(err) = error {
            self.reader_images
                .mark_failed(pending.is_private, target_url, err);
            return self.is_active_tab_in_reader();
        }
        if let Some(bytes) = base64_decode(&data_b64, MAX_READER_IMAGE_BYTES)
            && let Some(decoded) = decode_reader_image_bytes(
                &mime_type,
                &bytes,
                (width > 0 && height > 0).then_some((width, height)),
            )
        {
            self.reader_images
                .insert_ready(pending.is_private, target_url, decoded);
        } else {
            self.reader_images.mark_failed(
                pending.is_private,
                target_url,
                "failed to decode figure image".into(),
            );
        }
        self.is_active_tab_in_reader()
    }

    pub(crate) fn toggle_reader_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        if self.is_active_tab_in_reader() {
            self.exit_reader_mode(window, cx);
            return;
        }
        self.enter_reader_mode_with_view(ReaderViewMode::Rendered, window, cx);
    }

    pub(crate) fn exit_reader_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab_id) = self.controller.active_tab_id() else {
            return;
        };
        self.cancel_reader_scroll_inertia();
        self.reader_snapshots.cancel_reader_for_tab(tab_id);
        if let Some(vid) = self.controller.tab(tab_id).and_then(|t| t.view_id) {
            self.pending_reader_navigations.remove(&vid);
            self.pending_reader_nav_timeouts.remove(&vid);
        }
        if let Some(removed) = self.reader_tabs.remove(&tab_id) {
            if let Some(req_id) = removed.pending_request_id {
                self.reader_snapshot_timeouts.remove(&req_id);
            }
            if removed.cef_hidden
                && let Some(vid) = self.controller.active_view_id()
            {
                self.set_cef_view_hidden_for_reader(vid, false, window);
            }
            self.focus_page(window, cx);
            cx.notify();
        }
    }

    pub(crate) fn cancel_reader_scroll_inertia(&mut self) {
        self.reader_scroll_inertia_task = None;
        self.reader_kinetic.reset();
    }

    pub(crate) fn apply_reader_kinetic_events(
        &mut self,
        tab_id: TabId,
        events: Vec<KineticWheelEvent>,
        is_coasting: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut any_moved = false;
        let mut hit_wall = false;
        if let Some(reader) = self.reader_tabs.get(&tab_id) {
            for ev in events {
                if ev.wheel.dy != 0.0 {
                    let (moved, boundary) =
                        apply_reader_vertical_scroll_delta(&reader.scroll_handle, ev.wheel.dy);
                    any_moved |= moved;
                    if boundary && is_coasting {
                        hit_wall = true;
                    }
                }
            }
        }
        if hit_wall {
            self.cancel_reader_scroll_inertia();
        }
        if any_moved {
            cx.notify();
        }
        hit_wall
    }

    pub(crate) fn step_reader_scroll_inertia(
        &mut self,
        tab_id: TabId,
        now: Instant,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> KineticNext {
        if !self.reader_tabs.contains_key(&tab_id) || self.reader_scroll_tab != Some(tab_id) {
            self.cancel_reader_scroll_inertia();
            return KineticNext::Idle;
        }
        let frame_interval = window
            .refresh_interval(cx)
            .unwrap_or(Duration::from_micros(16_667));
        let (events, next) = self.reader_kinetic.tick(now, frame_interval);
        let hit_wall =
            self.apply_reader_kinetic_events(tab_id, events, self.reader_kinetic.is_coasting(), cx);
        if hit_wall || next == KineticNext::Idle {
            self.reader_scroll_inertia_task = None;
            return KineticNext::Idle;
        }
        next
    }

    pub(crate) fn ensure_reader_scroll_inertia_task(
        &mut self,
        tab_id: TabId,
        initial_wait: Duration,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.reader_scroll_inertia_task.is_some()
            && self.reader_scroll_tab == Some(tab_id)
            && !initial_wait.is_zero()
        {
            return;
        }
        self.reader_scroll_tab = Some(tab_id);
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
                        shell.step_reader_scroll_inertia(tab_id, now, window, cx)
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
        self.reader_scroll_inertia_task = Some(task);
    }

    pub(crate) fn handle_reader_scroll(
        &mut self,
        tab_id: TabId,
        event: &ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.reader_tabs.contains_key(&tab_id) {
            return;
        }
        if self.reader_scroll_tab != Some(tab_id) {
            self.cancel_reader_scroll_inertia();
            self.reader_scroll_tab = Some(tab_id);
        }
        let window_x = f32::from(event.position.x);
        let window_y = f32::from(event.position.y);
        let mods = web::flags(event.modifiers);
        match event.delta {
            ScrollDelta::Pixels(delta) => {
                let dx = f32::from(delta.x);
                let dy = f32::from(delta.y);
                let (events, next) = self.reader_kinetic.on_pixel_scroll(
                    Instant::now(),
                    window_x,
                    window_y,
                    dx,
                    dy,
                    web::touch_phase(event.touch_phase),
                    mods,
                );
                let hit_wall = self.apply_reader_kinetic_events(tab_id, events, false, cx);
                if hit_wall {
                    return;
                }
                match next {
                    KineticNext::Idle => {
                        self.reader_scroll_inertia_task = None;
                    }
                    KineticNext::Wait(delay) => {
                        self.ensure_reader_scroll_inertia_task(tab_id, delay, window, cx);
                    }
                }
            }
            ScrollDelta::Lines(delta) => {
                self.cancel_reader_scroll_inertia();
                let dy = delta.y * READER_LINE_SCROLL_PX;
                if let Some(reader) = self.reader_tabs.get(&tab_id) {
                    let (moved, _) = apply_reader_vertical_scroll_delta(&reader.scroll_handle, dy);
                    if moved {
                        cx.notify();
                    }
                }
            }
        }
    }

    pub(crate) fn dispatch_live_reader_snapshot_for_tab(
        &mut self,
        tab_id: TabId,
        view_id: ViewId,
        target_view_mode: ReaderViewMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.reader_tabs.contains_key(&tab_id) {
            return;
        }
        let is_private = self.controller.tab(tab_id).is_some_and(|t| t.is_private);
        let (url, title) = self.tab_url_and_title_for_reader(tab_id, Some(view_id));

        if let Some(Page::Web(route)) = self
            .controller
            .tab(tab_id)
            .map(|t| Page::from_stored_url(&t.current_url))
            && embedded_fixture_html(&route).is_some()
        {
            self.set_cef_view_hidden_for_reader(view_id, true, window);
            let mut reader_state = ReaderTabState::from_source(
                ReaderSource::LocalFixture(route),
                &self.config_manager.config().reader,
                true,
            );
            reader_state.view_mode = target_view_mode;
            reader_state.is_private = is_private;
            self.reader_tabs.insert(tab_id, reader_state);
            self.request_reader_figures_for_tab(tab_id, Some(view_id));
            cx.notify();
            return;
        }

        if Self::is_live_http_url(&url) && self.host.is_some() {
            if let Some(cached) = self.reader_snapshots.lookup_cached(view_id, &url) {
                self.set_cef_view_hidden_for_reader(view_id, true, window);
                let reader_cfg = self.config_manager.config().reader.clone();
                if let Some(reader) = self.reader_tabs.get_mut(&tab_id) {
                    reader.apply_live_snapshot(cached, &reader_cfg, true);
                    reader.view_mode = target_view_mode;
                }
                self.request_reader_figures_for_tab(tab_id, Some(view_id));
                cx.notify();
                return;
            }
            let request_id = self.reader_snapshots.begin_request(
                view_id,
                url.clone(),
                PendingSnapshotIntent::EnterReader {
                    tab_id,
                    target_view_mode,
                },
            );
            if let Some(reader) = self.reader_tabs.get_mut(&tab_id) {
                reader.loading = true;
                reader.pending_request_id = Some(request_id);
                reader.update_loading_target(url, title);
            }
            if let Some(host) = &self.host {
                host.extract_dom_snapshot(view_id, request_id);
            }
            self.schedule_dom_snapshot_timeout(request_id, Some(window), cx);
            cx.notify();
            return;
        }

        // Non-http(s) fallback (e.g., native Start/About page).
        self.reader_tabs.remove(&tab_id);
        self.set_cef_view_hidden_for_reader(view_id, false, window);
        cx.notify();
    }

    /// Navigate `tab_id` to `page` while keeping Reader Mode open and immersive so clicking a
    /// link inside an article transitions directly into Reader Mode for the target page.
    pub(crate) fn navigate_in_reader(
        &mut self,
        tab_id: TabId,
        page: Page,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_reader_scroll_inertia();
        self.cancel_passkey_if_active();
        self.chrome.overlay = None;
        self.address_editing = false;
        self.chrome.fullscreen_bar_revealed = false;

        let target_view_mode = self
            .reader_tabs
            .get(&tab_id)
            .map(|r| r.view_mode)
            .unwrap_or(ReaderViewMode::Rendered);
        let is_private = self.controller.tab(tab_id).is_some_and(|t| t.is_private);
        let target_url = page.address().to_owned();
        let target_title = tab_display_label(page.default_title(), &target_url);

        self.reader_snapshots.cancel_reader_for_tab(tab_id);
        if let Some(old_req) = self
            .reader_tabs
            .get(&tab_id)
            .and_then(|r| r.pending_request_id)
        {
            self.reader_snapshot_timeouts.remove(&old_req);
        }

        // 1. Local `omasium://` fixture page: navigate and swap Reader immediately with zero flash.
        if let Page::Web(ref route) = page
            && embedded_fixture_html(route).is_some()
        {
            if let Some(vid) = self.controller.tab(tab_id).and_then(|t| t.view_id) {
                self.invalidate_reader_snapshot_for_view(vid);
                self.pending_reader_navigations.remove(&vid);
                self.pending_reader_nav_timeouts.remove(&vid);
            }
            if let Ok(effects) = self.controller.navigate_tab(tab_id, page.clone()) {
                self.apply_engine_effects(effects, window, cx);
            }
            let vid = self.controller.tab(tab_id).and_then(|t| t.view_id);
            let cef_hidden = vid.is_some();
            if let Some(v) = vid {
                self.set_cef_view_hidden_for_reader(v, true, window);
            }
            let mut reader_state = ReaderTabState::from_source(
                ReaderSource::LocalFixture(route.clone()),
                &self.config_manager.config().reader,
                cef_hidden,
            );
            reader_state.view_mode = target_view_mode;
            reader_state.is_private = is_private;
            self.reader_tabs.insert(tab_id, reader_state);
            self.request_reader_figures_for_tab(tab_id, vid);
            self.sync_note_editor_for_active_tab(window, cx);
            self.controller.save_session_snapshot();
            self.restore_address(window, cx);
            self.focus_page(window, cx);
            cx.notify();
            return;
        }

        // 2. Non-web built-in pages (Start / About / SurfaceTest): navigate normally out of Reader.
        if !matches!(page, Page::Web(_)) {
            self.navigate_to(page, window, cx);
            return;
        }

        // 3. Live `http(s)` web page: immediately render the calm GPUI Reader loading screen
        //    (zero flash of raw HTML), unhide CEF briefly underneath so JS/CSS hydration runs
        //    at full foreground speed, and auto-extract as soon as CEF finishes loading!
        let old_vid = self.controller.tab(tab_id).and_then(|t| t.view_id);
        let prior_document = old_vid
            .and_then(|v| self.views.get(&v))
            .map_or(0, |v| v.document_id());
        if let Some(v) = old_vid {
            self.invalidate_reader_snapshot_for_view(v);
            self.set_cef_view_hidden_for_reader(v, false, window);
        }
        let loading_state = ReaderTabState::loading_live(
            target_url,
            target_title,
            target_view_mode,
            &self.config_manager.config().reader,
            is_private,
            0,
        );
        self.reader_tabs.insert(tab_id, loading_state);

        if let Ok(effects) = self.controller.navigate_tab(tab_id, page) {
            self.apply_engine_effects(effects, window, cx);
        }
        if let Some(vid) = self.controller.tab(tab_id).and_then(|t| t.view_id) {
            self.pending_reader_navigations.insert(
                vid,
                PendingReaderNavigation {
                    tab_id,
                    target_view_mode,
                    prior_document,
                    committed: false,
                    is_private,
                },
            );
            self.pending_reader_nav_timeouts.remove(&vid);
        }
        self.sync_note_editor_for_active_tab(window, cx);
        self.controller.save_session_snapshot();
        self.restore_address(window, cx);
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn arm_sticky_reader_for_active_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_id) = self.controller.active_tab_id() else {
            return;
        };
        let (target_view_mode, is_private, old_req) = {
            let Some(reader) = self.reader_tabs.get(&tab_id) else {
                return;
            };
            (
                reader.view_mode,
                reader.is_private,
                reader.pending_request_id,
            )
        };
        self.cancel_reader_scroll_inertia();
        self.reader_snapshots.cancel_reader_for_tab(tab_id);
        if let Some(old_req) = old_req {
            self.reader_snapshot_timeouts.remove(&old_req);
        }
        if let Some(vid) = self.controller.tab(tab_id).and_then(|t| t.view_id) {
            let prior_document = self.views.get(&vid).map_or(0, |v| v.document_id());
            self.set_cef_view_hidden_for_reader(vid, false, window);
            if let Some(reader_mut) = self.reader_tabs.get_mut(&tab_id) {
                reader_mut.loading = true;
                reader_mut.cef_hidden = false;
                reader_mut.pending_request_id = None;
            }
            self.pending_reader_navigations.insert(
                vid,
                PendingReaderNavigation {
                    tab_id,
                    target_view_mode,
                    prior_document,
                    committed: false,
                    is_private,
                },
            );
            self.pending_reader_nav_timeouts.remove(&vid);
        }
        cx.notify();
    }

    pub(crate) fn on_reader_nav_committed(
        &mut self,
        view_id: ViewId,
        document: u64,
        committed_url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_reader_navigations.get_mut(&view_id) else {
            return;
        };
        let tab_id = pending.tab_id;
        pending.committed = true;
        pending.prior_document = document;
        if let Some(reader) = self.reader_tabs.get_mut(&tab_id) {
            reader.update_loading_target(
                committed_url.to_owned(),
                tab_display_label("", committed_url),
            );
        }
        // Post-commit safety net: if a slow tracker keeps `Loading { busy: true }` open for
        // more than 2.5 s after commit, extract the already-hydrated DOM anyway.
        let task = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2_500))
                .await;
            let _ = this.update_in(cx, |shell, window, cx| {
                if let Some(pending) = shell.pending_reader_navigations.remove(&view_id) {
                    shell.pending_reader_nav_timeouts.remove(&view_id);
                    shell.dispatch_live_reader_snapshot_for_tab(
                        pending.tab_id,
                        view_id,
                        pending.target_view_mode,
                        window,
                        cx,
                    );
                }
            });
        });
        self.pending_reader_nav_timeouts.insert(view_id, task);
        cx.notify();
    }

    pub(crate) fn on_reader_nav_load_finished(
        &mut self,
        view_id: ViewId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_reader_navigations.remove(&view_id) else {
            return;
        };
        self.pending_reader_nav_timeouts.remove(&view_id);
        self.dispatch_live_reader_snapshot_for_tab(
            pending.tab_id,
            view_id,
            pending.target_view_mode,
            window,
            cx,
        );
    }

    pub(crate) fn on_reader_nav_failed(
        &mut self,
        view_id: ViewId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_reader_nav_timeouts.remove(&view_id);
        if let Some(pending) = self.pending_reader_navigations.remove(&view_id) {
            self.reader_snapshots.cancel_reader_for_tab(pending.tab_id);
            if let Some(removed) = self.reader_tabs.remove(&pending.tab_id)
                && let Some(req_id) = removed.pending_request_id
            {
                self.reader_snapshot_timeouts.remove(&req_id);
            }
            self.set_cef_view_hidden_for_reader(view_id, false, window);
            cx.notify();
        }
    }

    pub(crate) fn set_reader_view_mode(&mut self, mode: ReaderViewMode, cx: &mut Context<Self>) {
        if let Some(tid) = self.controller.active_tab_id()
            && let Some(reader) = self.reader_tabs.get_mut(&tid)
        {
            reader.view_mode = mode;
            cx.notify();
        }
    }

    pub(crate) fn toggle_reader_view_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_active_tab_in_reader() {
            self.enter_reader_mode_with_view(ReaderViewMode::RawMarkdown, window, cx);
            return;
        }
        if let Some(tid) = self.controller.active_tab_id()
            && let Some(reader) = self.reader_tabs.get_mut(&tid)
        {
            reader.toggle_view_mode();
            cx.notify();
        }
    }

    pub(crate) fn set_reader_extract_mode(&mut self, mode: ExtractMode, cx: &mut Context<Self>) {
        if let Some(tid) = self.controller.active_tab_id() {
            if let Some(reader) = self.reader_tabs.get_mut(&tid) {
                reader.set_extract_mode(mode, &self.config_manager.config().reader);
            }
            let active_vid = self.controller.active_view_id();
            self.request_reader_figures_for_tab(tid, active_vid);
            cx.notify();
        }
    }

    pub(crate) fn adjust_reader_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        if let Some(tid) = self.controller.active_tab_id()
            && let Some(reader) = self.reader_tabs.get_mut(&tid)
        {
            reader.adjust_font_size(delta);
            cx.notify();
        }
    }

    pub(crate) fn toggle_reader_font_family(&mut self, cx: &mut Context<Self>) {
        if let Some(tid) = self.controller.active_tab_id()
            && let Some(reader) = self.reader_tabs.get_mut(&tid)
        {
            reader.toggle_font_family();
            cx.notify();
        }
    }

    pub(crate) fn select_reader_heading(&mut self, heading_idx: usize, cx: &mut Context<Self>) {
        if let Some(tid) = self.controller.active_tab_id()
            && let Some(reader) = self.reader_tabs.get_mut(&tid)
        {
            reader.select_heading(heading_idx);
            cx.notify();
        }
    }

    pub(crate) fn select_reader_footnote(&mut self, footnote_id: String, cx: &mut Context<Self>) {
        if let Some(tid) = self.controller.active_tab_id()
            && let Some(reader) = self.reader_tabs.get_mut(&tid)
        {
            reader.select_footnote(footnote_id);
            cx.notify();
        }
    }

    pub(crate) fn copy_reader_code_block(&mut self, code: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(code));
        self.show_toast_bg("Copied code block", cx);
    }

    pub(crate) fn copy_active_markdown(&mut self, cx: &mut Context<Self>) {
        let copy_fmt = self.config_manager.config().reader.copy_format;
        if let Some(reader) = self.active_reader_state()
            && !reader.loading
        {
            let markdown = reader.markdown_for_copy(copy_fmt);
            let words = reader.result.report.word_count;
            cx.write_to_clipboard(ClipboardItem::new_string(markdown));
            self.show_toast_bg(format!("Copied Markdown · {words} words"), cx);
            return;
        }

        if let Some(tab_id) = self.controller.active_tab_id()
            && let Some(vid) = self.controller.active_view_id()
            && self.host.is_some()
        {
            let url = self.committed_address().to_owned();
            if Self::is_live_http_url(&url) {
                let request_id = self.reader_snapshots.begin_request(
                    vid,
                    url,
                    PendingSnapshotIntent::CopyMarkdown {
                        tab_id,
                        copy_format: copy_fmt,
                    },
                );
                if let Some(host) = &self.host {
                    host.extract_dom_snapshot(vid, request_id);
                }
                self.schedule_dom_snapshot_timeout(request_id, None, cx);
                return;
            }
        }

        let source = self.build_reader_source_for_active_tab();
        let tmp = ReaderTabState::from_source(source, &self.config_manager.config().reader, false);
        let markdown = format_copy_markdown(&tmp.result.document, copy_fmt);
        let words = tmp.result.report.word_count;
        cx.write_to_clipboard(ClipboardItem::new_string(markdown));
        self.show_toast_bg(format!("Copied Markdown · {words} words"), cx);
    }

    pub(crate) fn copy_active_address(&mut self, cx: &mut Context<Self>) {
        let addr = self.committed_address().to_owned();
        if addr.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(addr));
        self.show_toast_bg("Copied address", cx);
    }

    // -------------------------------------------------------------------------
    // Reading List (`Read` tab & Offline Native Reader Mode)
    // -------------------------------------------------------------------------

    pub(crate) fn save_active_to_reading_list(
        &mut self,
        explicit_private_consent: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_private = self.controller.active_tab().is_some_and(|t| t.is_private);
        if is_private && !explicit_private_consent {
            self.open_overlay(OverlayKind::PrivateReadingConsent, window, cx);
            return;
        }

        if let Some(reader) = self.active_reader_state()
            && !reader.loading
        {
            let result = reader.result.clone();
            self.persist_reading_list_extract_result(result, explicit_private_consent, window, cx);
            return;
        }

        if let Some(tab_id) = self.controller.active_tab_id()
            && let Some(vid) = self.controller.active_view_id()
            && self.host.is_some()
        {
            let url = self.committed_address().to_owned();
            if Self::is_live_http_url(&url) {
                if let Some(cached) = self.reader_snapshots.lookup_cached(vid, &url) {
                    let result = ReaderTabState::from_source(
                        ReaderSource::LiveHtml {
                            url: cached.url,
                            title: cached.title,
                            html: cached.html,
                            selection_html: cached.selection_html,
                        },
                        &self.config_manager.config().reader,
                        false,
                    )
                    .result;
                    self.persist_reading_list_extract_result(
                        result,
                        explicit_private_consent,
                        window,
                        cx,
                    );
                    return;
                }
                let request_id = self.reader_snapshots.begin_request(
                    vid,
                    url,
                    PendingSnapshotIntent::SaveToReadingList {
                        tab_id,
                        explicit_private_consent,
                    },
                );
                if let Some(host) = &self.host {
                    host.extract_dom_snapshot(vid, request_id);
                }
                self.schedule_dom_snapshot_timeout(request_id, Some(window), cx);
                return;
            }
        }

        let source = self.build_reader_source_for_active_tab();
        let result =
            ReaderTabState::from_source(source, &self.config_manager.config().reader, false).result;
        self.persist_reading_list_extract_result(result, explicit_private_consent, window, cx);
    }

    pub(crate) fn persist_reading_list_extract_result(
        &mut self,
        result: omasium_extract::ExtractResult,
        explicit_private_consent: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_private = self.controller.active_tab().is_some_and(|t| t.is_private);

        let now_ms = self.now_wall_ms();
        let url = result
            .document
            .metadata
            .url
            .clone()
            .unwrap_or_else(|| self.committed_address().to_owned());

        // Use `omasium-library::ReadingListManager` for all http(s) web pages, writing
        // a real plain-text `.md` file with YAML frontmatter + SQLite FTS5 indexing!
        if url.starts_with("http://") || url.starts_with("https://") {
            let mut req = if is_private {
                SaveReadingRequest::private_window(
                    url.clone(),
                    now_ms as i64,
                    explicit_private_consent,
                )
            } else {
                SaveReadingRequest::new(url.clone(), now_ms as i64)
            };
            if !is_private {
                req.workspace_name = Some(self.controller.workspace_chip_label());
                req.profile_name = Some(self.controller.active_profile_name());
            }
            match self.controller.save_to_reading_list(&result, req) {
                Ok(entry) => {
                    self.show_toast(
                        format!(
                            "Saved to Reading List · {} ({} words)",
                            entry.file_name, entry.word_count
                        ),
                        window,
                        cx,
                    );
                }
                Err(err) => {
                    self.show_toast(format!("Reading List save failed: {err}"), window, cx);
                }
            }
            return;
        }

        // Local `omasium://` fixture pages fallback (still writes clean `.md` + indexes in SQLite).
        let reading_dir = expand_notes_dir(&self.config_manager.config().reading_list.dir);
        let date_tag = format_date_prefix(now_ms);
        let saved = save_article_to_reading_list_file(&result, &reading_dir, &date_tag);

        match saved {
            Ok((path, markdown)) => {
                let title = result
                    .document
                    .metadata
                    .title
                    .clone()
                    .unwrap_or_else(|| tab_display_label("", &url));
                let site = result
                    .document
                    .metadata
                    .site
                    .clone()
                    .unwrap_or_else(|| host_from_url(&url));
                let rec_id = self.ulids.generate(now_ms);
                if let Some(store) = self.controller.store_mut() {
                    let rec = ReadingItemRecord {
                        id: rec_id,
                        url: url.clone(),
                        canonical_url: canonical_url(&url),
                        title: title.clone(),
                        site,
                        author: result.document.metadata.author.clone(),
                        file_path: path.display().to_string(),
                        content_sha256: format!("{:016x}", markdown.len()),
                        status: ReadingStatus::Unread,
                        scroll_pct: 0.0,
                        word_count: result.report.word_count as u32,
                        tags: Vec::new(),
                        saved_at_ms: now_ms as i64,
                        hlc_ts: store.next_hlc(now_ms),
                        deleted_at: None,
                    };
                    let _ = store.upsert_reading_item(&rec, &markdown);
                }
                self.show_toast(
                    format!("Saved to Reading List · {} words", result.report.word_count),
                    window,
                    cx,
                );
            }
            Err(err) => {
                self.show_toast(format!("Reading List save failed: {err}"), window, cx);
            }
        }
    }

    pub(crate) fn open_reading_list_item(
        &mut self,
        id: Ulid,
        url: String,
        title: String,
        file_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let loaded = if let Ok(doc) = self.controller.read_reading_document(id) {
            Some((doc.entry.file_path, doc.raw_markdown))
        } else {
            let direct = PathBuf::from(&file_path);
            let candidate = if direct.is_absolute() {
                direct
            } else {
                self.controller
                    .reading_list_manager()
                    .dir()
                    .join(&file_path)
            };
            candidate
                .is_file()
                .then(|| {
                    fs::read_to_string(&candidate)
                        .ok()
                        .map(|raw| (candidate, raw))
                })
                .flatten()
        };

        if let Some((path, raw_markdown)) = loaded {
            // Open saved local `.md` offline directly in Native GPUI Reader Mode (0 Chromium renderers!).
            let Some(tab_id) = self.controller.active_tab_id() else {
                return;
            };
            let active_vid = self.controller.active_view_id();
            let cef_hidden = active_vid.is_some();
            if let Some(vid) = active_vid {
                self.suspend_page_interaction(window, cx);
                self.set_cef_view_hidden_for_reader(vid, true, window);
            }
            let source = ReaderSource::OfflineReadingFile {
                path,
                url: url.clone(),
                raw_markdown,
            };
            let is_private = self.controller.active_tab().is_some_and(|t| t.is_private);
            let mut reader_state = ReaderTabState::from_source(
                source,
                &self.config_manager.config().reader,
                cef_hidden,
            );
            reader_state.is_private = is_private;
            self.reader_tabs.insert(tab_id, reader_state);
            self.request_reader_figures_for_tab(tab_id, None);
            if self.right_panel.maximized {
                self.right_panel.restore_from_maximize();
            }
            self.focus_page(window, cx);
            self.show_toast(
                format!("Opened \"{title}\" offline in Reader Mode"),
                window,
                cx,
            );
            return;
        }
        // Fallback: navigate to original URL and activate Reader Mode.
        self.navigate_to(Page::from_stored_url(&url), window, cx);
        self.toggle_reader_mode(window, cx);
    }

    pub(crate) fn set_read_status_filter(
        &mut self,
        filter: Option<ReadingStatus>,
        cx: &mut Context<Self>,
    ) {
        self.right_panel.read_status_filter = filter;
        cx.notify();
    }

    pub(crate) fn set_reading_item_status(
        &mut self,
        id: Ulid,
        status: ReadingStatus,
        cx: &mut Context<Self>,
    ) {
        let _ = self.controller.set_reading_item_status(id, status);
        cx.notify();
    }

    pub(crate) fn delete_reading_item(&mut self, id: Ulid, cx: &mut Context<Self>) {
        let now_ms = self.now_wall_ms();
        if self.controller.delete_reading_item(id).is_err()
            && let Some(store) = self.controller.store_mut()
        {
            let _ = store.soft_delete_reading_item(id, now_ms);
        }
        self.sync_manager
            .record_reading_item_delete(&id.to_string(), now_ms);
        cx.notify();
    }

    pub(crate) fn default_bookmarks_html_path(&self) -> PathBuf {
        if let Some(custom) = std::env::var_os("OMASIUM_BOOKMARKS_HTML")
            && !custom.is_empty()
        {
            return PathBuf::from(custom);
        }
        expand_tilde(&self.config_manager.config().downloads.dir).join("omasium-bookmarks.html")
    }

    pub(crate) fn import_bookmarks_html_default(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = self.default_bookmarks_html_path();
        match self.controller.import_bookmarks_html_from_path(&path) {
            Ok(outcome) => {
                self.show_toast(
                    format!(
                        "Imported {} bookmarks ({} updated) from {}",
                        outcome.inserted_count,
                        outcome.updated_count,
                        path.display()
                    ),
                    window,
                    cx,
                );
            }
            Err(err) => {
                self.show_toast(
                    format!("Import HTML failed ({}): {err}", path.display()),
                    window,
                    cx,
                );
            }
        }
    }

    pub(crate) fn export_bookmarks_html_default(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = self.default_bookmarks_html_path();
        match self.controller.export_bookmarks_html_to_path(&path) {
            Ok(bytes) => {
                self.show_toast(
                    format!("Exported bookmarks ({bytes} B) to {}", path.display()),
                    window,
                    cx,
                );
            }
            Err(err) => {
                self.show_toast(format!("Export HTML failed: {err}"), window, cx);
            }
        }
    }
}

mod a11y_view;
mod adapter;
mod engine;
mod page_input;
mod shell;
mod theme;
mod web;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::{
    AnyElement, App, Bounds, ClipboardItem, Context, CursorStyle, Entity, FocusHandle, Focusable,
    FontWeight, KeyBinding, KeyDownEvent, Modifiers, ModifiersChangedEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Role, ScrollDelta, ScrollEvent,
    StyleRefinement, Task, WeakEntity, Window, WindowBounds, WindowOptions, actions, canvas, div,
    prelude::*, px, rgb,
};
use gpui_base::input::{InputAccessibility, InputEvent, InputState, TextareaState};
use omasium::diagnostics::{
    CHECK_FRAMES_USAGE, CheckFramesOptions, FrameMode, ReportInputs, build_report,
    cef_to_vk_format_name, evaluate_case, format_summary, parse_modifier, skipped_case,
};
use omasium::gpu_surface::{
    GpuSurfaceToken, create_synthetic_checkerboard_surface, to_consumer_capabilities,
};
use omasium::pointer::{KineticNext, KineticScroller, KineticWheelEvent, PointerButton};
use omasium::{Control, RenderMode, Route, frame_rate_from_interval};
use omasium_config::{ConfigManager, PanelTab, VaultBackend};
use omasium_core::{
    FolderId, FolderKind, PinId, RailEntry, SplitAxis, SplitPane, TabId, Ulid, UlidGenerator,
};
use omasium_engine::ViewId;
use omasium_extract::ExtractMode;
use omasium_library::{SaveReadingRequest, expand_tilde};
use omasium_notes::{NoteAccessContext, NoteScope, NotesError, NotesStore, expand_notes_dir};
use omasium_omarchy::MprisCommand;
use omasium_store::{
    BookmarkRecord, NoteMetaRecord, NoteScopeKind, ReadingItemRecord, ReadingStatus, ShieldMode,
};
use omasium_webauthn::{CeremonyContext, TrustedFrameContext, WebAuthnRequest};

use page_input::PageInput;
use shell::agent_tab::{
    AgentLaunchContext, AgentTabController, default_omasium_socket_path,
    detect_omarchy_default_agent, resolve_agent_project_dir,
};
use shell::archive::{
    ArchiveAction, ArchiveEntry, ArchiveScope, forget_archive_entry, query_archive_entries,
    render_archive_page,
};
use shell::automation_bridge::{
    LiveCdpBridge, LiveTabTarget, is_live_automation_action, spawn_live_automation_action,
};
use shell::broker_bridge::{
    BrokerBridgeServer, BrokerRequestEnvelope, BrokerUiEffects,
    dispatch_broker_action_with_private_step,
};
use shell::cef_engine::{
    DetachedTabTransfer, Page, ShellController, open_default_store, store_to_wire_shield_mode,
};
use shell::context_menu::{ContextMenuAction, ContextMenuState, ContextMenuTarget};
use shell::desktop_drag::export_download_uri_to_wayland;
use shell::devtools::{DevToolsDock, DevToolsDrawerState, render_devtools_header};
use shell::extensions::ExtensionsManager;
use shell::find_bar::{FindBarState, count_text_matches, render_find_bar};
use shell::host_protocol::{
    ContextMenuEditAction, ContextMenuRequest, HostCommand, MAX_READER_IMAGE_BYTES, base64_decode,
    validate_reader_image_url,
};
use shell::icons::{Icon, icon_svg, keybind_tooltip};
use shell::layout::{
    PanelPresentation, RAIL_WIDTH, TOP_BAR_HEIGHT, UltraNarrowSide, WorkspaceSwitcherPlacement,
};
use shell::omarchy_bridge::{
    MprisBridge, await_mpris_shutdown, decision_url, resolve_cli_launch_url,
};
use shell::origin::{canonical_url, host_from_url, tab_display_label};
use shell::overview::{
    OverviewFilter, OverviewTarget, collect_overview_sections, render_overview_page,
    step_overview_index,
};
use shell::palette::{PaletteAction, PaletteItem, PaletteSources, build_palette_results};
use shell::panel::{
    RightPanelState, RightPanelSurface, config_shield_to_store, open_note_in_external_editor,
    open_path_with_xdg, page_has_note, render_right_panel, resolve_active_note_key,
    reveal_path_in_folder, save_note_with_privacy_guard,
};
use shell::passkey_modal::{
    PasskeyKeyAction, PasskeyModalSession, PasskeyPreviewStage, classify_passkey_key,
};
use shell::peek_pip::{WindowMode, render_peek_bar, render_pip_bar};
use shell::permissions::{PendingPermissionPrompt, render_permission_prompt_card};
use shell::rail::RailDragItem;
use shell::rail::render_left_rail;
use shell::reader_view::{
    CachedDomSnapshot, PendingReaderNavigation, PendingSnapshotIntent, READER_LINE_SCROLL_PX,
    ReaderImageCache, ReaderImageEntry, ReaderSnapshotManager, ReaderSource, ReaderTabState,
    ReaderViewMode, SnapshotResolution, apply_reader_vertical_scroll_delta, collect_figure_urls,
    decode_data_image_uri, decode_reader_image_bytes, embedded_fixture_html, format_copy_markdown,
    html_from_a11y_tree, render_reader_viewport, resolve_local_fixture_figure_image,
    save_article_to_reading_list_file,
};
use shell::settings::{SettingsSection, SettingsSnapshot, render_settings_page};
use shell::shortcuts::{
    EscapeAction, EscapeContext, FocusRegion, HELD_CTRL_HINT_DELAY, HeldCtrlHints,
    HeldCtrlTransition, cycle_focus_region, resolve_escape_action,
};
use shell::sync_bridge::LiveSyncManager;
use shell::topbar::{
    TopbarNavState, compute_download_pill, compute_folded_audio_pill, render_top_bar,
};
use shell::trust_surfaces::{
    LoanDuration, SupervisionManager, TrustModalState, render_connected_tab_banner,
};
use shell::vault_picker::{VaultPickerSession, vault_about_summary};
use shell::views::{
    OverlayKind, RailFolderPrompt, ShellChromeState, render_mru_switcher, render_overlay,
};
use theme::Theme;
use web::{DetachedSurfaceSnapshot, LiveHost, TabSurface};

actions!(
    omasium,
    [
        FocusAddress,
        Cancel,
        Quit,
        NewTab,
        CloseTab,
        ReopenTab,
        Back,
        Forward,
        Reload,
        PageTab,
        PageBackTab,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        ToggleDevTools,
        FindInPage,
        FindNext,
        FindPrev,
        ViewSource,
        PrintPage,
        ToggleRail,
        ToggleRightPanel,
        MaximizeRightPanel,
        OpenNoteTab,
        OpenAgentTab,
        OpenReadTab,
        SaveToReadingList,
        ToggleReaderMode,
        ToggleReaderView,
        CopyMarkdown,
        CopyAddress,
        ToggleArchive,
        ToggleDownloadsArchive,
        ToggleWorkspaceDropdown,
        ToggleTabOverview,
        ToggleSettings,
        ToggleShortcutGuide,
        TogglePalette,
        TogglePaletteCommands,
        ToggleDialog,
        ToggleBookmark,
        ToggleTabMute,
        ToggleFullscreen,
        CycleFocusForward,
        CycleFocusBackward,
        PrevTab,
        NextTab,
        MruNextTab,
        MruPrevTab,
        SelectTab1,
        SelectTab2,
        SelectTab3,
        SelectTab4,
        SelectTab5,
        SelectTab6,
        SelectTab7,
        SelectTab8,
        SelectTab9,
        SelectWorkspace1,
        SelectWorkspace2,
        SelectWorkspace3,
        SelectWorkspace4,
        SelectWorkspace5,
        SelectWorkspace6,
        SelectWorkspace7,
        SelectWorkspace8,
        SelectWorkspace9,
        OpenPrivateWorkspace,
        OpenVaultPicker,
        NewWindow,
        OpenPeek,
        PromotePeek,
        TogglePip
    ]
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RenderPreference {
    Auto,
    Software,
    Accelerated,
}

struct SyntheticSurfaceState {
    token: Option<GpuSurfaceToken>,
    device_generation: u64,
    size: (u32, u32),
    overlay_visible: bool,
    error: Option<String>,
}

struct PendingReaderImageRequest {
    view_id: ViewId,
    is_private: bool,
    url: String,
}

pub(crate) struct Shell {
    controller: ShellController,
    config_manager: ConfigManager,
    notes_store: NotesStore,
    ulids: UlidGenerator,
    render_preference: RenderPreference,
    window_mode: WindowMode,
    focus: FocusHandle,
    rail_focus: FocusHandle,
    right_panel_focus: FocusHandle,
    agent_focus: FocusHandle,
    dialog_close_focus: FocusHandle,
    passkey_modal_focus: FocusHandle,
    vault_modal_focus: FocusHandle,
    trust_modal_focus: FocusHandle,
    focus_region: FocusRegion,
    address: Entity<InputState>,
    address_editing: bool,
    palette_input: Entity<InputState>,
    archive_filter: Entity<InputState>,
    overview_filter_input: Entity<InputState>,
    read_filter: Entity<InputState>,
    saved_filter: Entity<InputState>,
    history_filter: Entity<InputState>,
    downloads_filter: Entity<InputState>,
    new_workspace_input: Entity<InputState>,
    rail_folder_input: Entity<InputState>,
    bookmark_folder_input: Entity<InputState>,
    zap_selector_input: Entity<InputState>,
    extension_path_input: Entity<InputState>,
    find_input: Entity<InputState>,
    note_textarea: Entity<TextareaState>,
    note_syncing_programmatically: bool,
    page_input: Entity<PageInput>,
    invalid: bool,
    engine: Option<String>,
    chrome: ShellChromeState,
    right_panel: RightPanelState,
    agent_tab: AgentTabController,
    reader_tabs: BTreeMap<TabId, ReaderTabState>,
    reader_snapshots: ReaderSnapshotManager,
    reader_images: ReaderImageCache,
    next_reader_image_req_id: u64,
    pending_reader_images: BTreeMap<u64, PendingReaderImageRequest>,
    reader_snapshot_timeouts: BTreeMap<u64, Task<()>>,
    reader_kinetic: KineticScroller,
    reader_scroll_inertia_task: Option<Task<()>>,
    reader_scroll_tab: Option<TabId>,
    pending_reader_navigations: BTreeMap<ViewId, PendingReaderNavigation>,
    pending_reader_nav_timeouts: BTreeMap<ViewId, Task<()>>,
    split_resize_drag: Option<(f32, f32, f32, SplitAxis)>,
    devtools_drawer: Option<DevToolsDrawerState>,
    devtools_resize_drag: Option<(f32, f32, DevToolsDock)>,
    find_bar: FindBarState,
    pending_permissions: Vec<PendingPermissionPrompt>,
    pending_before_unload: Option<(ViewId, bool)>,
    next_pdf_request_id: u64,
    held_ctrl: HeldCtrlHints,
    ctrl_hint_task: Option<Task<()>>,
    switcher_delay_task: Option<Task<()>>,
    toast_task: Option<Task<()>>,
    download_pill_task: Option<Task<()>>,
    mpris: MprisBridge,
    _mpris_cmd_task: Option<Task<()>>,
    private_step_guard: WindowPrivateStepGuard,
    passkey_session: Option<PasskeyModalSession>,
    passkey_poll_task: Option<Task<()>>,
    vault_session: Option<VaultPickerSession>,
    vault_summary_cache: (VaultBackend, String),
    vault_probe_inflight: bool,
    supervision: SupervisionManager,
    extensions_manager: ExtensionsManager,
    cdp_bridge: Arc<LiveCdpBridge>,
    sync_manager: LiveSyncManager,
    _ram_ticker_task: Option<Task<()>>,
    host: Option<LiveHost>,
    views: BTreeMap<ViewId, TabSurface>,
    favicons_by_view: BTreeMap<ViewId, Arc<gpui::Image>>,
    favicons_by_host: BTreeMap<String, Arc<gpui::Image>>,
    bound_input_view: Option<ViewId>,
    last_synced_color_scheme: Option<(bool, u32)>,
    last_disconnect_error: Option<String>,
    synthetic_surface: Option<SyntheticSurfaceState>,
    surface_registry: Option<Arc<gpui_renderer_wgpu::ExternalSurfaceRegistry>>,
    chrome_flags_cache: std::cell::RefCell<Option<ChromeFlagsCacheEntry>>,
    topbar_view: Entity<TopBarView>,
    left_rail_view: Entity<LeftRailView>,
    right_panel_view: Entity<RightPanelView>,
}

/// Cached GPUI entity for the Browser Top Bar (`Astra P1 #3`).
/// Observes `Shell` and `Theme`, so steady-state 120 Hz web frames notifying
/// `WebCanvasView` never re-run Top Bar rendering, layout, or painting.
struct TopBarView {
    shell: WeakEntity<Shell>,
}

impl Render for TopBarView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(shell_entity) = self.shell.upgrade() else {
            return div().w_full().h(px(TOP_BAR_HEIGHT)).into_any_element();
        };
        let theme = cx.global::<Theme>().clone();
        shell_entity.update(cx, |shell, shell_cx| {
            let editing = shell.editing(window, shell_cx);
            let committed_url = shell.committed_address().to_owned();
            let workspace_label = shell.controller.workspace_chip_label();
            let workspace_icon_key = shell.controller.active_workspace_icon();
            let is_private_ws = shell.controller.is_private_workspace_active();
            let pinned_extensions = shell.extensions_manager.pinned_badges(is_private_ws);
            let rail_open = !shell.controller.rail_folded();
            let (has_note, show_lowered_shield) = shell.active_chrome_flags();
            let download_linger =
                Duration::from_secs(shell.config_manager.config().downloads.pill_linger_secs);
            let download_pill =
                compute_download_pill(&shell.controller, Instant::now(), download_linger);
            let audio_pill = compute_folded_audio_pill(&shell.controller);
            let downloads_panel_open = shell.right_panel.is_downloads_open();
            let media_popover_open = shell.chrome.overlay == Some(OverlayKind::MediaPopover);
            let reader_active = shell.is_active_tab_in_reader();
            let active_zoom_percent = shell.active_zoom_percent();
            let nav_state = shell.active_topbar_nav_state();
            render_top_bar(
                &committed_url,
                &workspace_label,
                workspace_icon_key.as_deref(),
                is_private_ws,
                shell.chrome.workspace_switcher_placement,
                &shell.address,
                rail_open,
                shell.right_panel.open,
                has_note,
                show_lowered_shield,
                download_pill,
                audio_pill,
                downloads_panel_open,
                media_popover_open,
                reader_active,
                active_zoom_percent,
                pinned_extensions,
                editing,
                shell.invalid,
                nav_state,
                shell.chrome.overlay,
                shell.held_ctrl.is_visible(),
                &theme,
                shell_cx,
            )
            .into_any_element()
        })
    }
}

/// Cached GPUI entity for the Docked Left Rail (`Astra P1 #3`).
struct LeftRailView {
    shell: WeakEntity<Shell>,
}

impl Render for LeftRailView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(shell_entity) = self.shell.upgrade() else {
            return div().w(px(RAIL_WIDTH)).h_full().into_any_element();
        };
        let theme = cx.global::<Theme>().clone();
        shell_entity.update(cx, |shell, shell_cx| {
            render_left_rail(
                shell,
                &shell.controller,
                PanelPresentation::Docked,
                shell.chrome.workspace_switcher_placement,
                &shell.rail_focus,
                shell.held_ctrl.is_visible(),
                shell.chrome.overlay,
                shell.chrome.rail_folder_prompt.as_ref(),
                shell.chrome.rail_folder_error.as_deref(),
                &shell.rail_folder_input,
                &theme,
                shell_cx,
            )
            .into_any_element()
        })
    }
}

/// Cached GPUI entity for the Docked Right Siderail (`Astra P1 #3`).
/// Defers `active_right_panel_info()` and panel DOM construction until `Shell`
/// or panel child inputs actually change.
struct RightPanelView {
    shell: WeakEntity<Shell>,
}

impl Render for RightPanelView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(shell_entity) = self.shell.upgrade() else {
            return div().h_full().into_any_element();
        };
        let theme = cx.global::<Theme>().clone();
        shell_entity.update(cx, |shell, shell_cx| {
            let layout = shell.chrome_layout(window);
            let info = shell.active_right_panel_info(shell_cx);
            render_right_panel(
                shell,
                info,
                &shell.right_panel,
                PanelPresentation::Docked,
                layout.effective_right_panel_width,
                &shell.right_panel_focus,
                &shell.note_textarea,
                &shell.read_filter,
                &shell.saved_filter,
                &shell.bookmark_folder_input,
                &shell.history_filter,
                &shell.downloads_filter,
                &shell.zap_selector_input,
                &shell.extension_path_input,
                &shell.agent_tab,
                &shell.agent_focus,
                &theme,
                shell_cx,
            )
            .into_any_element()
        })
    }
}

struct ChromeFlagsCacheEntry {
    url: String,
    pin_id: Option<omasium_core::PinId>,
    has_note: bool,
    lowered_shield: bool,
}

impl Shell {
    pub(crate) fn effective_render_mode(&self) -> RenderMode {
        match self.render_preference {
            RenderPreference::Software => RenderMode::Software,
            RenderPreference::Accelerated => RenderMode::Accelerated,
            RenderPreference::Auto => {
                let has_wayland =
                    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|display| !display.is_empty());
                let supports_dmabuf = self.surface_registry.as_ref().is_some_and(|registry| {
                    to_consumer_capabilities(&registry.capabilities()).supports_dmabuf_import()
                });
                if has_wayland && supports_dmabuf {
                    RenderMode::Accelerated
                } else {
                    RenderMode::Software
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        page: Page,
        extra_pages: Vec<Page>,
        detached_transfer: Option<(DetachedTabTransfer, Option<DetachedSurfaceSnapshot>)>,
        allow_restore: bool,
        render_preference: RenderPreference,
        preview_passkey: Option<PasskeyPreviewStage>,
        window_mode: WindowMode,
        is_secondary_window: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let rail_focus = cx.focus_handle();
        let right_panel_focus = cx.focus_handle();
        let agent_focus = cx.focus_handle();
        let dialog_close_focus = cx.focus_handle();
        let passkey_modal_focus = cx.focus_handle();
        let vault_modal_focus = cx.focus_handle();
        let trust_modal_focus = cx.focus_handle();
        focus.focus(window, cx);

        // Load Lua configuration cleanly (falls back to built-in defaults if no config.lua exists).
        let mut config_manager = ConfigManager::new(ConfigManager::resolve_user_config_dir());
        let load_outcome = config_manager.load_initial();
        for diag in &load_outcome.diagnostics {
            eprintln!("omasium config: [{:?}] {}", diag.severity, diag.message);
        }
        let cfg = config_manager.config().clone();
        let notes_store = NotesStore::from_config(&cfg.notes);
        let right_panel = RightPanelState::from_config(&cfg.panel);

        // Run 4-stage external URL routing (hygiene -> OAuth guard -> rules -> reuse)
        // enriched with Hyprland `source_app` on CLI-launched `http(s)://` URLs,
        // preserving full `(workspace, profile, cross_profile_toast)` metadata.
        let cli_route_expl = if detached_transfer.is_none()
            && !allow_restore
            && let Page::Web(Route::Web(ref raw_url)) = page
        {
            resolve_cli_launch_url(raw_url, &cfg, config_manager.config_dir())
        } else {
            None
        };
        let (initial_page, routed_workspace, routed_profile, startup_route_toast) =
            if let Some(ref expl) = cli_route_expl {
                let (ws, prof) = match &expl.decision {
                    omasium_routing::RouteDecision::OpenTab {
                        workspace, profile, ..
                    }
                    | omasium_routing::RouteDecision::OAuthActiveProfile {
                        workspace,
                        profile,
                        ..
                    } => (workspace.clone(), Some(profile.clone())),
                    omasium_routing::RouteDecision::ReuseTab {
                        workspace, profile, ..
                    } => (workspace.clone(), Some(profile.clone())),
                    _ => (None, None),
                };
                let toast = expl
                    .cross_profile_toast
                    .as_ref()
                    .map(|t| format!("{} [{}]", t.message, t.undo_label));
                (
                    Page::from_stored_url(decision_url(&expl.decision)),
                    ws,
                    prof,
                    toast,
                )
            } else {
                (page, None, None, None)
            };

        let page_input = cx.new(|cx| PageInput::new(window.is_window_active(), cx));
        let store = if window_mode.is_ephemeral()
            || detached_transfer
                .as_ref()
                .is_some_and(|(t, _)| t.is_private)
        {
            None
        } else {
            open_default_store()
        };
        let effective_restore = detached_transfer.is_none()
            && allow_restore
            && !is_secondary_window
            && !window_mode.is_ephemeral();
        let (mut controller, mut initial_effects, adopted_surface) =
            if let Some((transfer, surf_snap)) = detached_transfer {
                let (ctrl, fx) = ShellController::new_with_detached_tab(&transfer, store);
                (ctrl, fx, surf_snap)
            } else {
                let (ctrl, fx) = ShellController::new_restoring_or_default(
                    initial_page.clone(),
                    store,
                    effective_restore,
                );
                (ctrl, fx, None)
            };
        controller.set_reading_list_config(&cfg.reading_list);
        controller.apply_memory_config(&cfg.memory);
        controller.sync_configured_workspaces(&cfg.workspaces);
        if let Some(ref ws_name) = routed_workspace
            && let Some(ws_fx) = controller.activate_workspace_by_name(ws_name)
        {
            initial_effects.extend(ws_fx);
            let profile_override = routed_profile
                .as_deref()
                .filter(|p| !p.trim().is_empty() && !p.eq_ignore_ascii_case("Main"))
                .and_then(|prof_name| {
                    controller
                        .profiles()
                        .into_iter()
                        .find(|p| p.name.eq_ignore_ascii_case(prof_name))
                        .map(|p| p.id)
                        .or_else(|| controller.create_profile(prof_name).ok())
                });
            if let Ok((_, open_fx)) = controller.open_new_tab_in_profile(
                initial_page.clone(),
                None,
                profile_override,
                true,
            ) {
                initial_effects.extend(open_fx);
            }
        }
        let active_profile_key = controller.active_profile_name();
        let extensions_manager = ExtensionsManager::open_default(&active_profile_key);
        let sync_data_dir = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local/share"))
            })
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("omasium");
        let sync_manager =
            LiveSyncManager::open(cfg.sync.clone(), &sync_data_dir).unwrap_or_else(|_| {
                LiveSyncManager::ephemeral(cfg.sync.clone(), sync_data_dir.join("sync"))
            });
        let cdp_bridge = Arc::new(LiveCdpBridge::new());
        if window_mode.is_minimal_chrome() || (!effective_restore && !cfg.rail.visible) {
            controller.set_rail_folded(true);
        }

        let initial_address = controller
            .active_tab()
            .map(|t| t.current_url.clone())
            .unwrap_or_else(|| "omasium://start".to_owned());

        let address = cx.new(|cx| {
            let mut field = InputState::new(window, cx).default_value(initial_address);
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput)).with_label(Some("Address".into())),
            );
            field
        });

        let palette_input = cx.new(|cx| {
            let mut field = InputState::new(window, cx)
                .placeholder("Search tabs, bookmarks, notes, history, URL, > commands, @ agents…");
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("Command palette search".into())),
            );
            field
        });

        let archive_filter = cx.new(|cx| {
            let mut field = InputState::new(window, cx).placeholder(
                "Search visited pages, reading list, saved bookmarks, notes, and downloads…",
            );
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("Filter archive".into())),
            );
            field
        });

        let overview_filter_input = cx.new(|cx| {
            let mut field =
                InputState::new(window, cx).placeholder("Filter tiled tabs, folders, hosts…");
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("Filter tab overview".into())),
            );
            field
        });

        let read_filter = cx.new(|cx| {
            let mut field = InputState::new(window, cx).placeholder("Search reading list…");
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("Search reading list".into())),
            );
            field
        });

        let saved_filter = cx.new(|cx| {
            let mut field = InputState::new(window, cx).placeholder("Search bookmarks…");
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("Search bookmarks".into())),
            );
            field
        });

        let history_filter = cx.new(|cx| {
            let mut field = InputState::new(window, cx).placeholder("Search history…");
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("Search history".into())),
            );
            field
        });

        let downloads_filter = cx.new(|cx| {
            let mut field = InputState::new(window, cx).placeholder("Search downloads…");
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("Search downloads".into())),
            );
            field
        });

        let new_workspace_input = cx.new(|cx| {
            let mut field = InputState::new(window, cx).placeholder("Workspace name…");
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("New workspace name".into())),
            );
            field
        });

        let rail_folder_input = cx.new(|cx| {
            let mut field = InputState::new(window, cx).placeholder("Folder name…");
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("Tab folder name".into())),
            );
            field
        });

        let bookmark_folder_input = cx.new(|cx| {
            let mut field = InputState::new(window, cx).placeholder("Folder (e.g. dev/rust)…");
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("Bookmark folder path".into())),
            );
            field
        });

        let zap_selector_input = cx.new(|cx| {
            let mut field = InputState::new(window, cx).placeholder("CSS selector (.banner)…");
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("Element Zapper CSS selector".into())),
            );
            field
        });

        let extension_path_input = cx.new(|cx| {
            let mut field =
                InputState::new(window, cx).placeholder("Path to unpacked extension dir or .crx…");
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("Extension path".into())),
            );
            field
        });

        let find_input = cx.new(|cx| {
            let mut field = InputState::new(window, cx).placeholder("Find in page…");
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("Find in page".into())),
            );
            field
        });

        let note_textarea = cx.new(|cx| {
            let mut area = TextareaState::new(window, cx)
                .soft_wrap(true)
                .auto_grow(14, 120)
                .placeholder("Write owner-only Markdown notes…");
            area.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some("Owner-only Markdown note editor".into())),
            );
            area
        });

        cx.subscribe_in(
            &address,
            window,
            |this, input, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::PressEnter { .. } => {
                        let value = input.read(cx).value();
                        let trimmed = value.trim();
                        if trimmed.eq_ignore_ascii_case("omasium://settings")
                            || trimmed.eq_ignore_ascii_case("omasium://settings/")
                        {
                            this.address_editing = false;
                            this.chrome.fullscreen_bar_revealed = false;
                            this.restore_address(window, cx);
                            this.open_overlay(OverlayKind::Settings, window, cx);
                        } else if let Some(page) = Page::resolve(&value) {
                            this.address_editing = false;
                            this.chrome.fullscreen_bar_revealed = false;
                            this.navigate_to(page, window, cx);
                        } else {
                            this.invalid = true;
                        }
                    }
                    InputEvent::Change => this.invalid = false,
                    InputEvent::Focus => {
                        this.address_editing = true;
                        this.suspend_page_interaction(window, cx);
                        this.page_input
                            .update(cx, |p, cx| p.suspend_for_address(cx));
                    }
                    InputEvent::Blur => {
                        this.address_editing = false;
                        this.chrome.fullscreen_bar_revealed = false;
                        this.restore_address(window, cx);
                        if this.chrome.overlay.is_none()
                            && !this.is_right_panel_text_focused(window, cx)
                        {
                            this.page_input.update(cx, |p, cx| {
                                let _ = p.resume_from_address(window, cx);
                            });
                        }
                    }
                }
                cx.notify();
            },
        )
        .detach();

        cx.subscribe_in(
            &palette_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.chrome.palette_selected = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    if this.chrome.overlay == Some(OverlayKind::Palette) {
                        let items = this.palette_items(cx);
                        if let Some(item) = items.get(this.chrome.palette_selected).cloned() {
                            this.execute_palette_action(item.action, None, window, cx);
                        }
                    }
                }
                InputEvent::Focus | InputEvent::Blur => {}
            },
        )
        .detach();

        cx.subscribe_in(
            &archive_filter,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.chrome.archive_selected = 0;
                    this.chrome.archive_delete_confirm_id = None;
                    this.chrome.archive_last_scrolled.set(None);
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    if this.chrome.overlay == Some(OverlayKind::Archive) {
                        let entries = this.archive_entries(cx);
                        if let Some(entry) = entries.get(this.chrome.archive_selected).cloned() {
                            this.open_archive_entry(entry, None, window, cx);
                        }
                    }
                }
                InputEvent::Focus | InputEvent::Blur => {}
            },
        )
        .detach();

        cx.subscribe_in(
            &overview_filter_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.chrome.overview_selected = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    if this.chrome.overlay == Some(OverlayKind::TabOverview) {
                        this.activate_selected_overview_card(window, cx);
                    }
                }
                InputEvent::Focus | InputEvent::Blur => {}
            },
        )
        .detach();

        cx.subscribe_in(
            &read_filter,
            window,
            |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Focus => {
                        this.focus_region = FocusRegion::RightPanel;
                        this.suspend_page_interaction(window, cx);
                        this.page_input
                            .update(cx, |p, cx| p.suspend_for_address(cx));
                    }
                    InputEvent::Change | InputEvent::PressEnter { .. } | InputEvent::Blur => {}
                }
                cx.notify();
            },
        )
        .detach();

        cx.subscribe_in(
            &saved_filter,
            window,
            |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Focus => {
                        this.focus_region = FocusRegion::RightPanel;
                        this.suspend_page_interaction(window, cx);
                        this.page_input
                            .update(cx, |p, cx| p.suspend_for_address(cx));
                    }
                    InputEvent::Change | InputEvent::PressEnter { .. } | InputEvent::Blur => {}
                }
                cx.notify();
            },
        )
        .detach();

        cx.subscribe_in(
            &history_filter,
            window,
            |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Focus => {
                        this.focus_region = FocusRegion::RightPanel;
                        this.suspend_page_interaction(window, cx);
                        this.page_input
                            .update(cx, |p, cx| p.suspend_for_address(cx));
                    }
                    InputEvent::Change | InputEvent::PressEnter { .. } | InputEvent::Blur => {}
                }
                cx.notify();
            },
        )
        .detach();

        cx.subscribe_in(
            &downloads_filter,
            window,
            |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Focus => {
                        this.focus_region = FocusRegion::RightPanel;
                        this.suspend_page_interaction(window, cx);
                        this.page_input
                            .update(cx, |p, cx| p.suspend_for_address(cx));
                    }
                    InputEvent::Change | InputEvent::PressEnter { .. } | InputEvent::Blur => {}
                }
                cx.notify();
            },
        )
        .detach();

        cx.subscribe_in(
            &new_workspace_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Change => {
                        this.chrome.new_workspace_error = None;
                    }
                    InputEvent::PressEnter { .. } => {
                        if this.chrome.overlay == Some(OverlayKind::WorkspaceDropdown)
                            && this.chrome.creating_workspace
                        {
                            this.submit_new_workspace(window, cx);
                        }
                    }
                    InputEvent::Focus | InputEvent::Blur => {}
                }
                cx.notify();
            },
        )
        .detach();

        cx.subscribe_in(
            &rail_folder_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Change => {
                        this.chrome.rail_folder_error = None;
                    }
                    InputEvent::PressEnter { .. } => {
                        if this.chrome.rail_folder_prompt.is_some() {
                            this.submit_rail_folder_prompt(window, cx);
                        }
                    }
                    InputEvent::Focus => {
                        this.focus_region = FocusRegion::LeftRail;
                        this.suspend_page_interaction(window, cx);
                        this.page_input
                            .update(cx, |p, cx| p.suspend_for_overlay(cx));
                    }
                    InputEvent::Blur => {}
                }
                cx.notify();
            },
        )
        .detach();

        cx.subscribe_in(
            &bookmark_folder_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Change => {
                        this.right_panel.new_bookmark_folder_error = None;
                    }
                    InputEvent::PressEnter { .. } => {
                        if this.right_panel.creating_bookmark_folder {
                            this.submit_new_bookmark_folder(window, cx);
                        }
                    }
                    InputEvent::Focus => {
                        this.focus_region = FocusRegion::RightPanel;
                        this.suspend_page_interaction(window, cx);
                        this.page_input
                            .update(cx, |p, cx| p.suspend_for_overlay(cx));
                    }
                    InputEvent::Blur => {}
                }
                cx.notify();
            },
        )
        .detach();

        cx.subscribe_in(
            &find_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Focus => {
                        this.suspend_page_interaction(window, cx);
                        this.page_input
                            .update(cx, |p, cx| p.suspend_for_address(cx));
                    }
                    InputEvent::Change => {
                        if this.find_bar.open {
                            this.run_find_in_page(true, false, cx);
                        }
                    }
                    InputEvent::PressEnter { .. } => {
                        if this.find_bar.open {
                            this.step_find_in_page(true, cx);
                        }
                    }
                    InputEvent::Blur => {}
                }
                cx.notify();
            },
        )
        .detach();

        cx.subscribe_in(
            &zap_selector_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Focus => {
                        this.focus_region = FocusRegion::RightPanel;
                        this.suspend_page_interaction(window, cx);
                        this.page_input
                            .update(cx, |p, cx| p.suspend_for_address(cx));
                    }
                    InputEvent::PressEnter { .. } => {
                        this.zap_selector_on_active(window, cx);
                    }
                    InputEvent::Change | InputEvent::Blur => {}
                }
                cx.notify();
            },
        )
        .detach();

        cx.subscribe_in(
            &note_textarea,
            window,
            |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Focus => {
                        this.focus_region = FocusRegion::RightPanel;
                        this.suspend_page_interaction(window, cx);
                        this.page_input
                            .update(cx, |p, cx| p.suspend_for_address(cx));
                    }
                    InputEvent::Change => {
                        this.sync_note_preview_cache(cx);
                        if !this.note_syncing_programmatically {
                            this.right_panel.note_dirty = true;
                            let is_private =
                                this.controller.active_tab().is_some_and(|t| t.is_private);
                            if is_private {
                                // Private window: NEVER auto-write silently! Prompt explicit consent.
                                this.right_panel.note_pending_private_consent = true;
                                this.right_panel.note_status_message =
                                    Some("Private tab · confirm before saving".into());
                            } else {
                                this.save_active_note(false, cx);
                            }
                        }
                    }
                    InputEvent::Blur => {
                        if this.right_panel.note_dirty
                            && !this.controller.active_tab().is_some_and(|t| t.is_private)
                        {
                            this.save_active_note(false, cx);
                        }
                    }
                    InputEvent::PressEnter { .. } => {}
                }
                cx.notify();
            },
        )
        .detach();

        cx.observe_window_activation(window, |this, window, cx| {
            let active = window.is_window_active();
            if !active {
                this.suspend_page_interaction(window, cx);
                this.cancel_held_ctrl_hints(cx);
                this.cancel_mru_cycle();
                this.finish_right_panel_resize(window, cx);
            } else if this.right_panel.open && this.right_panel.active_tab == PanelTab::Note {
                // Reload any external `$EDITOR` edits cleanly on window focus return.
                this.reload_active_note_if_changed_on_disk(window, cx);
            }
            this.page_input
                .update(cx, |p, cx| p.set_window_active(active, cx));
        })
        .detach();
        cx.observe_window_bounds(window, |_, _, cx| cx.notify())
            .detach();
        cx.observe_global::<Theme>(|this, cx| {
            this.sync_color_scheme_to_host(cx);
        })
        .detach();
        cx.observe_window_display(window, |this, window, cx| {
            this.sync_display_frame_rate(window, cx);
        })
        .detach();
        cx.observe_window_visibility(window, |this, visibility, _, _| {
            this.set_window_visible(visibility != gpui::WindowVisibility::Hidden);
        })
        .detach();
        cx.on_app_quit(|this, cx| {
            this.controller.save_session_snapshot();
            this.agent_tab.shutdown();
            this.private_step_guard.set_active(false);
            let mpris_done = this.mpris.begin_shutdown();
            let bg = cx.background_executor().clone();
            this.host.take();
            this.synthetic_surface.take();
            async move {
                await_mpris_shutdown(mpris_done, bg).await;
            }
        })
        .detach();

        let mut mpris = MprisBridge::start(cfg.media.clone(), Some(cx.background_executor()));
        let mpris_cmd_task = mpris.take_command_rx().map(|cmd_rx| {
            cx.spawn_in(window, async move |this, cx| {
                while let Ok(cmd) = cmd_rx.recv().await {
                    if this
                        .update_in(cx, |shell, window, cx| {
                            shell.handle_mpris_command(cmd, window, cx);
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            })
        });

        let private_step_guard = WindowPrivateStepGuard::new(cx);
        let initial_vault_summary = (
            cfg.vault.backend,
            vault_placeholder_summary(cfg.vault.backend),
        );

        cx.subscribe_in(
            &extension_path_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.install_extension_from_input(window, cx);
                }
            },
        )
        .detach();

        let ram_ticker_task = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                let keep_going = this
                    .update_in(cx, |shell, window, cx| {
                        shell.tick_ram_engine(window, cx);
                    })
                    .is_ok();
                if !keep_going {
                    break;
                }
            }
        });

        let shell_entity = cx.entity();
        let topbar_view = cx.new({
            let shell_entity = shell_entity.clone();
            move |cx| {
                cx.observe(&shell_entity, |_, _, cx| cx.notify()).detach();
                cx.observe_global::<Theme>(|_, cx| cx.notify()).detach();
                TopBarView {
                    shell: shell_entity.downgrade(),
                }
            }
        });
        let left_rail_view = cx.new({
            let shell_entity = shell_entity.clone();
            move |cx| {
                cx.observe(&shell_entity, |_, _, cx| cx.notify()).detach();
                cx.observe_global::<Theme>(|_, cx| cx.notify()).detach();
                LeftRailView {
                    shell: shell_entity.downgrade(),
                }
            }
        });
        let right_panel_view = cx.new({
            let shell_entity = shell_entity.clone();
            move |cx| {
                cx.observe(&shell_entity, |_, _, cx| cx.notify()).detach();
                cx.observe_global::<Theme>(|_, cx| cx.notify()).detach();
                RightPanelView {
                    shell: shell_entity.downgrade(),
                }
            }
        });
        let mut shell = Self {
            controller,
            config_manager,
            notes_store,
            ulids: UlidGenerator::default(),
            render_preference,
            window_mode,
            focus,
            rail_focus,
            right_panel_focus,
            agent_focus,
            dialog_close_focus,
            passkey_modal_focus,
            vault_modal_focus,
            trust_modal_focus,
            focus_region: FocusRegion::Page,
            address,
            address_editing: false,
            palette_input,
            archive_filter,
            overview_filter_input,
            read_filter,
            saved_filter,
            history_filter,
            downloads_filter,
            new_workspace_input,
            rail_folder_input,
            bookmark_folder_input,
            zap_selector_input,
            extension_path_input,
            find_input,
            note_textarea,
            note_syncing_programmatically: false,
            page_input,
            invalid: false,
            engine: None,
            chrome: ShellChromeState::default(),
            right_panel,
            agent_tab: AgentTabController::new(),
            reader_tabs: BTreeMap::new(),
            reader_snapshots: ReaderSnapshotManager::new(),
            reader_images: ReaderImageCache::new(),
            next_reader_image_req_id: 0,
            pending_reader_images: BTreeMap::new(),
            reader_snapshot_timeouts: BTreeMap::new(),
            reader_kinetic: KineticScroller::default(),
            reader_scroll_inertia_task: None,
            reader_scroll_tab: None,
            pending_reader_navigations: BTreeMap::new(),
            pending_reader_nav_timeouts: BTreeMap::new(),
            split_resize_drag: None,
            devtools_drawer: None,
            devtools_resize_drag: None,
            find_bar: FindBarState::default(),
            pending_permissions: Vec::new(),
            pending_before_unload: None,
            next_pdf_request_id: 1,
            held_ctrl: HeldCtrlHints::new(),
            ctrl_hint_task: None,
            switcher_delay_task: None,
            toast_task: None,
            download_pill_task: None,
            mpris,
            _mpris_cmd_task: mpris_cmd_task,
            private_step_guard,
            passkey_session: None,
            passkey_poll_task: None,
            vault_session: None,
            vault_summary_cache: initial_vault_summary,
            vault_probe_inflight: false,
            supervision: SupervisionManager::new(),
            extensions_manager,
            cdp_bridge,
            sync_manager,
            _ram_ticker_task: Some(ram_ticker_task),
            host: None,
            views: BTreeMap::new(),
            favicons_by_view: BTreeMap::new(),
            favicons_by_host: BTreeMap::new(),
            bound_input_view: None,
            last_synced_color_scheme: None,
            last_disconnect_error: None,
            synthetic_surface: None,
            surface_registry: gpui_renderer_wgpu::surface_registry_for_window(window),
            chrome_flags_cache: std::cell::RefCell::new(None),
            topbar_view,
            left_rail_view,
            right_panel_view,
        };
        shell.apply_engine_effects(initial_effects, window, cx);
        if let Some(snap) = adopted_surface
            && let Err(err) = shell.attach_transferred_view_surface(snap, window, cx)
        {
            eprintln!("omasium: failed to attach transferred view: {err}");
        }
        for extra_page in extra_pages {
            shell.open_page_in_new_tab(extra_page, window, cx);
        }
        if let Some(msg) = startup_route_toast {
            shell.show_toast(msg, window, cx);
        }
        shell.tick_ram_engine(window, cx);
        shell.sync_active_native_page(window, cx);
        shell.sync_note_editor_for_active_tab(window, cx);
        shell.focus_page(window, cx);
        if let Some(stage) = preview_passkey {
            shell.open_passkey_preview(stage, window, cx);
        }
        shell
    }

    fn now_wall_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(0))
            .unwrap_or(0)
    }

    pub(crate) fn store_favicon(
        &mut self,
        view_id: ViewId,
        page_url: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> bool {
        let Some(image) = shell::icons::decode_favicon_image(mime_type, bytes) else {
            return false;
        };
        self.favicons_by_view.insert(view_id, Arc::clone(&image));
        let host = host_from_url(page_url);
        if !host.is_empty() {
            if self.favicons_by_host.len() >= 256 {
                self.favicons_by_host.clear();
            }
            self.favicons_by_host.insert(host, image);
        }
        true
    }

    #[must_use]
    pub(crate) fn favicon_for_tab(
        &self,
        view_id: Option<ViewId>,
        url: &str,
    ) -> Option<&Arc<gpui::Image>> {
        if let Some(vid) = view_id
            && let Some(img) = self.favicons_by_view.get(&vid)
        {
            return Some(img);
        }
        self.favicon_for_url(url)
    }

    #[must_use]
    pub(crate) fn favicon_for_url(&self, url: &str) -> Option<&Arc<gpui::Image>> {
        let host = host_from_url(url);
        if host.is_empty() {
            return None;
        }
        self.favicons_by_host.get(&host)
    }

    #[must_use]
    pub(crate) fn thumbnail_for_view(&self, view_id: ViewId) -> Option<Arc<gpui::RenderImage>> {
        self.views
            .get(&view_id)
            .and_then(TabSurface::current_frame_image)
    }

    #[must_use]
    pub(crate) fn controller_tab_url(&self, tid: TabId) -> Option<String> {
        self.controller.tab(tid).map(|t| t.current_url.clone())
    }

    #[must_use]
    pub(crate) fn controller_pin_url(&self, pid: PinId) -> Option<String> {
        self.controller.pin(pid).map(|p| p.current_url.clone())
    }

    #[must_use]
    pub(crate) fn is_ctrl_k_passthrough_active(&self) -> bool {
        let url = self.committed_address();
        if url.starts_with("omasium://") {
            return false;
        }
        let host = host_from_url(url);
        !host.is_empty() && self.chrome.passthrough_ctrl_k_hosts.contains(&host)
    }

    pub(crate) fn toggle_passthrough_ctrl_k_for_active_host(&mut self, cx: &mut Context<Self>) {
        let url = self.committed_address().to_owned();
        if url.starts_with("omasium://") {
            return;
        }
        let host = host_from_url(&url);
        if host.is_empty() {
            return;
        }
        let enabled = if self.chrome.passthrough_ctrl_k_hosts.contains(&host) {
            self.chrome.passthrough_ctrl_k_hosts.remove(&host);
            false
        } else {
            self.chrome.passthrough_ctrl_k_hosts.insert(host.clone());
            true
        };
        self.show_toast_bg(
            if enabled {
                format!("Passing Ctrl K to {host}")
            } else {
                format!("Restored Ctrl K command palette on {host}")
            },
            cx,
        );
    }

    pub(crate) fn toggle_about_engine_diagnostics(&mut self, cx: &mut Context<Self>) {
        self.right_panel.engine_diagnostics_expanded =
            !self.right_panel.engine_diagnostics_expanded;
        cx.notify();
    }

    fn cancel_mru_cycle(&mut self) {
        self.switcher_delay_task = None;
        self.chrome.switcher_visible = false;
        self.controller.cancel_mru();
    }

    fn sync_note_preview_cache(&mut self, cx: &App) {
        let content = self.note_textarea.read(cx).value().to_string();
        let url = self.committed_address().to_owned();
        let title = self
            .right_panel
            .note_current_path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("Note")
            .to_owned();
        self.right_panel
            .update_note_preview_cache(&content, &title, Some(&url));
    }

    pub(crate) fn show_toast(
        &mut self,
        message: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chrome.toast_message = Some(message.into());
        self.toast_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2400))
                .await;
            let _ = this.update(cx, |shell, cx| {
                shell.chrome.toast_message = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn show_toast_bg(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.chrome.toast_message = Some(message.into());
        self.toast_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2400))
                .await;
            let _ = this.update(cx, |shell, cx| {
                shell.chrome.toast_message = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    // -------------------------------------------------------------------------
    // Store & Note Queries (merged cleanly across SQLite + NotesStore)
    // -------------------------------------------------------------------------

    pub(crate) fn invalidate_chrome_flags_cache(&self) {
        self.chrome_flags_cache.borrow_mut().take();
    }

    fn active_chrome_flags(&self) -> (bool, bool) {
        let Some(tab) = self.controller.active_tab() else {
            return (false, false);
        };
        let pin_id = tab.pin_id.or(tab.global_pin_id);
        if let Some(entry) = self.chrome_flags_cache.borrow().as_ref()
            && entry.url == tab.current_url
            && entry.pin_id == pin_id
        {
            return (entry.has_note, entry.lowered_shield);
        }
        let has_note = page_has_note(&self.notes_store, &tab.current_url, pin_id)
            || self.controller.active_has_note();
        let lowered_shield = self.controller.active_show_lowered_shield();
        *self.chrome_flags_cache.borrow_mut() = Some(ChromeFlagsCacheEntry {
            url: tab.current_url.clone(),
            pin_id,
            has_note,
            lowered_shield,
        });
        (has_note, lowered_shield)
    }

    pub(crate) fn active_has_note(&self) -> bool {
        self.active_chrome_flags().0
    }

    pub(crate) fn list_bookmarks_live(&self) -> Vec<BookmarkRecord> {
        self.controller.saved_bookmarks()
    }

    pub(crate) fn is_active_bookmarked_live(&self) -> bool {
        self.controller.is_active_bookmarked()
    }

    pub(crate) fn list_reading_items_live(&self) -> Vec<ReadingItemRecord> {
        self.controller.reading_items()
    }

    // -------------------------------------------------------------------------
    // Phase 5.3 Live Broker IPC, MPRIS & Download Pill Timers
    // -------------------------------------------------------------------------

    fn handle_broker_request(
        &mut self,
        envelope: BrokerRequestEnvelope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cfg = self.config_manager.config().clone();
        let cfg_dir = self.config_manager.config_dir().to_path_buf();
        let private_step_suspended = self.is_private_step_active();
        let action_name = envelope.request.action.as_str().to_owned();

        // Wave 3 · Live internal CEF CDP automation actions (`page.snapshot`, `page.click`,
        // `page.fill`, `page.press`, `page.wait`, `page.eval`, `page.extract_markdown`, `workflow.run`).
        if is_live_automation_action(&action_name) {
            if private_step_suspended && !envelope.caller.is_owner() {
                let _ = envelope
                    .reply_tx
                    .send(omasium_protocol::ActionResponse::err(
                        &envelope.request,
                        omasium_protocol::ActionStatus::Denied,
                        "private_step_suspended",
                        "automation is suspended during an active Private Step",
                    ));
                return;
            }
            let target_tab = envelope
                .request
                .target
                .tab_id
                .as_deref()
                .and_then(|raw| raw.parse::<TabId>().ok())
                .and_then(|tid| self.controller.tab(tid))
                .or_else(|| self.controller.active_tab());
            let Some(tab) = target_tab else {
                let _ = envelope
                    .reply_tx
                    .send(omasium_protocol::ActionResponse::err(
                        &envelope.request,
                        omasium_protocol::ActionStatus::StaleTarget,
                        "no_active_tab",
                        "no live tab available for automation",
                    ));
                return;
            };
            let Some(view_id) = tab.view_id else {
                let _ = envelope
                    .reply_tx
                    .send(omasium_protocol::ActionResponse::err(
                        &envelope.request,
                        omasium_protocol::ActionStatus::Unsupported,
                        "tab_not_web_view",
                        "target tab does not have a live CEF web view",
                    ));
                return;
            };
            let Some(sender) = self.host.as_ref().map(LiveHost::sender) else {
                let _ = envelope
                    .reply_tx
                    .send(omasium_protocol::ActionResponse::err(
                        &envelope.request,
                        omasium_protocol::ActionStatus::Disconnected,
                        "cef_host_unavailable",
                        "CEF live host is not running",
                    ));
                return;
            };
            let doc_rev = self
                .views
                .get(&view_id)
                .map_or(1, |v| v.document_id().max(1));
            let target = LiveTabTarget {
                tab_id: tab.id.to_string(),
                view_id: view_id.raw(),
                url: tab.current_url.clone(),
                title: tab.title.clone(),
                document_revision: doc_rev,
                is_private: tab.is_private,
                profile_name: self.controller.active_profile_name(),
            };
            spawn_live_automation_action(
                envelope.caller,
                envelope.request,
                target,
                Arc::clone(&self.cdp_bridge),
                sender,
                Some(cfg_dir.join("workflows")),
                envelope.reply_tx,
            );
            return;
        }

        // Wave 3 · Live local-first CRDT multi-device sync actions (`sync.status`, `sync.now`, `sync.export`, `sync.import`).
        if matches!(
            action_name.as_str(),
            "sync.status" | "sync.now" | "sync.export" | "sync.import"
        ) {
            let resp = self.handle_sync_broker_action(&envelope.caller, &envelope.request);
            let _ = envelope.reply_tx.send(resp);
            cx.notify();
            return;
        }

        // Wave 4 · Multi-window, Little Omasium Peek, and Floating Picture-in-Picture broker actions.
        if matches!(
            action_name.as_str(),
            "window.open"
                | "tab.detach"
                | "peek.open"
                | "peek.promote"
                | "peek.close"
                | "pip.toggle"
                | "pip.close"
        ) {
            let resp =
                self.handle_window_broker_action(&envelope.caller, &envelope.request, window, cx);
            let _ = envelope.reply_tx.send(resp);
            cx.notify();
            return;
        }

        // Wave 5 · External Agent Trust Surfaces, Lending, Private Hand-off & Supervision.
        if matches!(
            action_name.as_str(),
            "supervision.request_grant"
                | "supervision.request_loan"
                | "supervision.private_step_enter"
                | "supervision.private_step_resume"
                | "supervision.decision_approve"
                | "supervision.decision_deny"
                | "supervision.status"
                | "loan.read"
        ) {
            let resp = self.handle_supervision_broker_action(
                &envelope.caller,
                &envelope.request,
                window,
                cx,
            );
            let _ = envelope.reply_tx.send(resp);
            cx.notify();
            return;
        }

        if action_name == "settings.open" {
            let section = envelope
                .request
                .args
                .get("section")
                .and_then(serde_json::Value::as_str)
                .and_then(|s| match s.to_ascii_lowercase().as_str() {
                    "general" => Some(SettingsSection::General),
                    "appearance" => Some(SettingsSection::Appearance),
                    "reader" => Some(SettingsSection::Reader),
                    "privacy" | "shield" => Some(SettingsSection::Privacy),
                    "system" | "memory" | "sync" => Some(SettingsSection::System),
                    "lua" | "config" => Some(SettingsSection::LuaConfig),
                    _ => None,
                });
            if let Some(sec) = section {
                self.chrome.settings_section = sec;
            }
            if self.chrome.overlay != Some(OverlayKind::Settings) {
                self.open_overlay(OverlayKind::Settings, window, cx);
            }
            let _ = envelope.reply_tx.send(omasium_protocol::ActionResponse::ok(
                &envelope.request,
                serde_json::json!({
                    "open": true,
                    "section": self.chrome.settings_section.label(),
                }),
            ));
            cx.notify();
            return;
        }

        let (resp, ui_fx) = dispatch_broker_action_with_private_step(
            &envelope.caller,
            &envelope.request,
            &mut self.controller,
            &mut self.right_panel,
            Some(self.mpris.controller().as_ref()),
            &cfg,
            &cfg_dir,
            private_step_suspended,
        );
        self.apply_broker_ui_effects(ui_fx, window, cx);
        let _ = envelope.reply_tx.send(resp);
        cx.notify();
    }

    fn handle_sync_broker_action(
        &mut self,
        caller: &omasium_broker::CallerIdentity,
        req: &omasium_protocol::ActionRequest,
    ) -> omasium_protocol::ActionResponse {
        if !caller.is_owner() {
            return omasium_protocol::ActionResponse::err(
                req,
                omasium_protocol::ActionStatus::Denied,
                "owner_only_action",
                "sync actions are strictly owner-only",
            );
        }
        let now_ms = self.now_wall_ms();
        match req.action.as_str() {
            "sync.status" => {
                let snap = self.sync_manager.snapshot();
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::to_value(snap).unwrap_or_default(),
                )
            }
            "sync.now" => {
                match self
                    .sync_manager
                    .sync_now(self.controller.store_mut(), now_ms, true)
                {
                    Ok(report) => omasium_protocol::ActionResponse::ok(
                        req,
                        serde_json::json!({
                            "report": report,
                            "status": self.sync_manager.snapshot(),
                        }),
                    ),
                    Err(err) => omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::Unsupported,
                        "sync_failed",
                        err.to_string(),
                    ),
                }
            }
            "sync.export" => {
                let Some(path) = req.args.get("path").and_then(serde_json::Value::as_str) else {
                    return omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::Unsupported,
                        "missing_parameter",
                        "sync.export requires string parameter 'path'",
                    );
                };
                let pass = req
                    .args
                    .get("passphrase")
                    .and_then(serde_json::Value::as_str);
                match self.sync_manager.export_bundle_to_path(
                    std::path::Path::new(path),
                    pass,
                    now_ms,
                ) {
                    Ok(ops) => omasium_protocol::ActionResponse::ok(
                        req,
                        serde_json::json!({ "path": path, "ops_exported": ops }),
                    ),
                    Err(err) => omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::Unsupported,
                        "sync_export_failed",
                        err.to_string(),
                    ),
                }
            }
            "sync.import" => {
                let Some(path) = req.args.get("path").and_then(serde_json::Value::as_str) else {
                    return omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::Unsupported,
                        "missing_parameter",
                        "sync.import requires string parameter 'path'",
                    );
                };
                let pass = req
                    .args
                    .get("passphrase")
                    .and_then(serde_json::Value::as_str);
                match self.sync_manager.import_bundle_from_path(
                    std::path::Path::new(path),
                    pass,
                    self.controller.store_mut(),
                    now_ms,
                ) {
                    Ok(ops) => omasium_protocol::ActionResponse::ok(
                        req,
                        serde_json::json!({
                            "path": path,
                            "ops_imported": ops,
                            "status": self.sync_manager.snapshot(),
                        }),
                    ),
                    Err(err) => omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::Unsupported,
                        "sync_import_failed",
                        err.to_string(),
                    ),
                }
            }
            _ => omasium_protocol::ActionResponse::err(
                req,
                omasium_protocol::ActionStatus::Unsupported,
                "unknown_sync_action",
                "unsupported sync action",
            ),
        }
    }

    pub(crate) fn sync_now_live(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now_ms = self.now_wall_ms();
        match self
            .sync_manager
            .sync_now(self.controller.store_mut(), now_ms, true)
        {
            Ok(report) => {
                self.show_toast(
                    format!(
                        "Synced: +{} pushed, {} merged",
                        report.ops_appended, report.ops_read
                    ),
                    window,
                    cx,
                );
            }
            Err(err) => {
                self.show_toast(format!("Sync failed: {err}"), window, cx);
            }
        }
        cx.notify();
    }

    // -------------------------------------------------------------------------
    // Wave 4 · Multi-Window, Little Omasium Peek, Floating PiP, Routing & Drag-Out
    // -------------------------------------------------------------------------

    fn handle_window_broker_action(
        &mut self,
        caller: &omasium_broker::CallerIdentity,
        req: &omasium_protocol::ActionRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> omasium_protocol::ActionResponse {
        if !caller.is_owner() {
            return omasium_protocol::ActionResponse::err(
                req,
                omasium_protocol::ActionStatus::Denied,
                "owner_only_action",
                "window/peek/pip actions are owner-only",
            );
        }
        match req.action.as_str() {
            "window.open" => {
                let page = req
                    .args
                    .get("url")
                    .and_then(serde_json::Value::as_str)
                    .map(Page::from_stored_url)
                    .unwrap_or(Page::Start);
                self.open_new_browser_window(Some(page.clone()), cx);
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::json!({ "opened": true, "app_id": WindowMode::Browser.app_id(), "url": page.address() }),
                )
            }
            "tab.detach" => {
                let target = req
                    .target
                    .tab_id
                    .as_deref()
                    .and_then(|s| s.parse::<TabId>().ok())
                    .or_else(|| self.controller.active_tab_id());
                if let Some(tid) = target {
                    self.detach_tab_to_new_window(tid, window, cx);
                    omasium_protocol::ActionResponse::ok(
                        req,
                        serde_json::json!({ "detached": true, "tab_id": tid.to_string() }),
                    )
                } else {
                    omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::StaleTarget,
                        "no_active_tab",
                        "no tab to detach",
                    )
                }
            }
            "peek.open" => {
                let url = req
                    .args
                    .get("url")
                    .and_then(serde_json::Value::as_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| self.committed_address().to_owned());
                self.open_peek_window(Some(url.clone()), cx);
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::json!({ "opened": true, "app_id": WindowMode::Peek.app_id(), "url": url }),
                )
            }
            "peek.promote" => {
                self.promote_peek_to_main(window, cx);
                omasium_protocol::ActionResponse::ok(req, serde_json::json!({ "promoted": true }))
            }
            "peek.close" | "pip.close" => {
                if self.window_mode.is_minimal_chrome() {
                    window.remove_window();
                }
                omasium_protocol::ActionResponse::ok(req, serde_json::json!({ "closed": true }))
            }
            "pip.toggle" => {
                self.open_pip_window(None, cx);
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::json!({ "opened": true, "app_id": WindowMode::Pip.app_id() }),
                )
            }
            _ => omasium_protocol::ActionResponse::err(
                req,
                omasium_protocol::ActionStatus::Unsupported,
                "unknown_window_action",
                "unsupported window action",
            ),
        }
    }

    pub(crate) fn open_new_browser_window(&mut self, page: Option<Page>, cx: &mut Context<Self>) {
        let initial = page.unwrap_or(Page::Start);
        open_omasium_window(
            initial,
            Vec::new(),
            None,
            false,
            self.render_preference,
            None,
            WindowMode::Browser,
            true,
            cx,
        );
    }

    pub(crate) fn detach_tab_to_new_window(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controller.tab_count() <= 1 {
            self.show_toast("Already the only tab in this window", window, cx);
            return;
        }
        let Ok((transfer, detach_effects)) = self.controller.detach_tab_live(tab_id) else {
            return;
        };
        let surface_snap = transfer
            .view_id
            .and_then(|vid| self.detach_view_surface_for_transfer(vid, window, cx));
        let fallback_page = Page::from_stored_url(&transfer.url);
        let is_private = transfer.is_private;
        self.apply_engine_effects(detach_effects, window, cx);
        self.sync_active_native_page(window, cx);
        self.sync_note_editor_for_active_tab(window, cx);
        self.controller.save_session_snapshot();
        cx.notify();

        open_omasium_window(
            fallback_page,
            Vec::new(),
            Some((transfer, surface_snap)),
            false,
            self.render_preference,
            None,
            WindowMode::Browser,
            true,
            cx,
        );
        self.show_toast(
            if is_private {
                "Detached live Private tab to new window"
            } else {
                "Detached live tab to new window"
            },
            window,
            cx,
        );
    }

    pub(crate) fn move_tab_to_other_window(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controller.tab_count() <= 1 {
            self.show_toast("Already the only tab in this window", window, cx);
            return;
        }
        let Some(tab_private) = self.controller.tab(tab_id).map(|t| t.is_private) else {
            return;
        };
        let current_win_id = window.window_handle().window_id();
        let target_browser = cx.try_global::<OpenBrowserWindows>().and_then(|reg| {
            reg.entries
                .iter()
                .rev()
                .find_map(|(win_handle, shell_weak)| {
                    if win_handle.window_id() == current_win_id {
                        return None;
                    }
                    let shell = shell_weak.upgrade()?;
                    let read = shell.read(cx);
                    if read.window_mode != WindowMode::Browser {
                        return None;
                    }
                    // Keep Private and non-Private windows strictly isolated.
                    if read.controller.is_private_workspace_active() != tab_private {
                        return None;
                    }
                    Some((*win_handle, shell))
                })
        });
        let Some((target_win_handle, target_shell)) = target_browser else {
            self.detach_tab_to_new_window(tab_id, window, cx);
            return;
        };
        let Ok((transfer, detach_effects)) = self.controller.detach_tab_live(tab_id) else {
            return;
        };
        let surface_snap = transfer
            .view_id
            .and_then(|vid| self.detach_view_surface_for_transfer(vid, window, cx));
        self.apply_engine_effects(detach_effects, window, cx);
        self.sync_active_native_page(window, cx);
        self.sync_note_editor_for_active_tab(window, cx);
        self.controller.save_session_snapshot();
        cx.notify();

        let _ = target_win_handle.update(cx, |_, target_win, cx| {
            target_shell.update(cx, |shell, cx| {
                if let Ok((_, attach_fx)) = shell.controller.attach_detached_tab(&transfer) {
                    shell.apply_engine_effects(attach_fx, target_win, cx);
                    if let Some(snap) = surface_snap
                        && let Err(err) =
                            shell.attach_transferred_view_surface(snap, target_win, cx)
                    {
                        eprintln!("omasium: failed attaching moved tab surface: {err}");
                    }
                    shell.sync_active_native_page(target_win, cx);
                    shell.sync_note_editor_for_active_tab(target_win, cx);
                    shell.controller.save_session_snapshot();
                    shell.focus_page(target_win, cx);
                    shell.show_toast("Moved live tab here", target_win, cx);
                    cx.notify();
                }
            });
            target_win.activate_window();
        });
    }

    pub(crate) fn open_peek_window(&mut self, url: Option<String>, cx: &mut Context<Self>) {
        let raw = url
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| self.committed_address().to_owned());
        let page = Page::from_stored_url(&raw);
        open_omasium_window(
            page,
            Vec::new(),
            None,
            false,
            self.render_preference,
            None,
            WindowMode::Peek,
            true,
            cx,
        );
    }

    pub(crate) fn open_pip_window(&mut self, url: Option<String>, cx: &mut Context<Self>) {
        let raw = url
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| self.committed_address().to_owned());
        let page = Page::from_stored_url(&raw);
        open_omasium_window(
            page,
            Vec::new(),
            None,
            false,
            self.render_preference,
            None,
            WindowMode::Pip,
            true,
            cx,
        );
    }

    pub(crate) fn promote_peek_to_main(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.window_mode.is_minimal_chrome() {
            return;
        }
        let url = self.committed_address().to_owned();
        let page = Page::from_stored_url(&url);
        let render_pref = self.render_preference;
        let current_win_id = window.window_handle().window_id();

        // First try zero-blocking same-process promotion directly into an open primary Browser window.
        // Note: windows use `gpui_base::Root` as their root view, so look up live Browser `Shell`
        // entities via `OpenBrowserWindows` instead of downcasting the window handle to `Shell`.
        let target_browser = cx.try_global::<OpenBrowserWindows>().and_then(|reg| {
            reg.entries.iter().find_map(|(win_handle, shell_weak)| {
                if win_handle.window_id() == current_win_id {
                    return None;
                }
                let shell = shell_weak.upgrade()?;
                if shell.read(cx).window_mode == WindowMode::Browser {
                    Some((*win_handle, shell))
                } else {
                    None
                }
            })
        });
        if let Some((target_win_handle, target_shell)) = target_browser {
            let page_clone = page.clone();
            if target_win_handle
                .update(cx, |_, target_win, cx| {
                    target_shell.update(cx, |shell, cx| {
                        shell.open_page_in_new_tab(page_clone, target_win, cx);
                    });
                    target_win.activate_window();
                })
                .is_ok()
            {
                window.remove_window();
                return;
            }
        }

        // Otherwise attempt non-blocking cross-process broker IPC off the GPUI thread,
        // falling back to opening a new Browser window if no primary instance answers.
        let sock = shell::broker_bridge::resolve_broker_socket_path();
        let token_path = PathBuf::from(format!("{}.token", sock.display()));
        window.remove_window();
        cx.spawn(async move |_, cx| {
            let promoted = cx
                .background_executor()
                .spawn(async move {
                    if !sock.exists() {
                        return false;
                    }
                    let Ok(raw_tok) = std::fs::read_to_string(&token_path) else {
                        return false;
                    };
                    if raw_tok.trim().is_empty() {
                        return false;
                    }
                    let Ok(mut client) = omasium_broker::BrokerClient::connect_owner(
                        &sock,
                        omasium_broker::PairingToken::from_raw(raw_tok.trim().to_owned()),
                    ) else {
                        return false;
                    };
                    let req = omasium_protocol::ActionRequest::new(
                        "peek-promote",
                        omasium_protocol::ActionId::new("tab.open"),
                    )
                    .with_args(serde_json::json!({ "url": url, "activate": true }));
                    client
                        .send(&req)
                        .is_ok_and(|r| r.status == omasium_protocol::ActionStatus::Ok)
                })
                .await;
            if !promoted {
                cx.update(|app| {
                    open_omasium_window(
                        page,
                        Vec::new(),
                        None,
                        false,
                        render_pref,
                        None,
                        WindowMode::Browser,
                        true,
                        app,
                    );
                });
            }
        })
        .detach();
    }

    pub(crate) fn toggle_site_routing_rule_for_active(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = self.committed_address().to_owned();
        let host = host_from_url(&url);
        if host.is_empty() || !(url.starts_with("http://") || url.starts_with("https://")) {
            self.show_toast("Site routing applies to http(s) sites", window, cx);
            return;
        }
        let mut store = omasium_routing::RoutingTomlStore::new(
            self.config_manager.config_dir().join("routing.toml"),
        );
        if let Ok(existing) = store.load_rules()
            && let Some(found) = existing.into_iter().find(|r| {
                r.host
                    .as_deref()
                    .is_some_and(|h| h.eq_ignore_ascii_case(&host))
            })
            && store.remove_rule(&found.id).unwrap_or(false)
        {
            self.show_toast(format!("Cleared site routing rule for {host}"), window, cx);
            cx.notify();
            return;
        }
        let ws = self.controller.workspace_chip_label();
        let profile = Some(self.controller.active_profile_name());
        let cfg = self.config_manager.config();
        match omasium_routing::plan_one_click_site_rule(
            cfg,
            &url,
            omasium_routing::SiteRuleScope::HostOnly,
            ws.clone(),
            profile,
            None,
        ) {
            Ok(omasium_routing::OneClickRulePlan::SaveToRoutingToml { rule }) => {
                let now_ms = self.now_wall_ms();
                match store.add_rule(rule, now_ms) {
                    Ok(_) => {
                        self.show_toast(
                            format!("Always open {host} in {ws} (saved to routing.toml)"),
                            window,
                            cx,
                        );
                    }
                    Err(err) => {
                        self.show_toast(format!("Failed saving route: {err}"), window, cx);
                    }
                }
            }
            Ok(omasium_routing::OneClickRulePlan::CopyLuaSnippet { lua_snippet, .. }) => {
                cx.write_to_clipboard(ClipboardItem::new_string(lua_snippet));
                self.show_toast(
                    "config.lua defines routing.rules — copied Lua rule snippet",
                    window,
                    cx,
                );
            }
            Err(err) => {
                self.show_toast(format!("Routing rule error: {err}"), window, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn export_download_uri_live(
        &mut self,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match export_download_uri_to_wayland(&path) {
            Ok(uri_list) => {
                cx.write_to_clipboard(ClipboardItem::new_string(uri_list.trim().to_owned()));
                self.show_toast(
                    "Copied file URI (ready to paste/drop into apps)",
                    window,
                    cx,
                );
            }
            Err(err) => {
                self.show_toast(format!("Could not export file URI: {err}"), window, cx);
            }
        }
    }

    // -------------------------------------------------------------------------
    // Native Omarchy-Themed GPUI Passkey Modal & Private Step (`BWB-1691`)
    // -------------------------------------------------------------------------

    #[must_use]
    pub(crate) fn active_passkey_session(&self) -> Option<&PasskeyModalSession> {
        self.passkey_session.as_ref()
    }

    #[must_use]
    pub(crate) fn passkey_modal_focus(&self) -> &FocusHandle {
        &self.passkey_modal_focus
    }

    #[must_use]
    pub(crate) fn is_private_step_active(&self) -> bool {
        self.passkey_session
            .as_ref()
            .is_some_and(PasskeyModalSession::is_private_step_active)
            || self.chrome.overlay == Some(OverlayKind::PasskeyModal)
            || self.supervision.is_private_step_active()
    }

    fn sync_broker_private_step(&self) {
        self.private_step_guard
            .set_active(self.is_private_step_active());
    }

    // -------------------------------------------------------------------------
    // Wave 5 · External Agent Trust Surfaces, Lending, Private Hand-off & Bar Chip
    // -------------------------------------------------------------------------

    #[must_use]
    pub(crate) fn active_trust_modal(&self) -> Option<&TrustModalState> {
        self.supervision.active_modal.as_ref()
    }

    #[must_use]
    pub(crate) fn trust_modal_focus(&self) -> &FocusHandle {
        &self.trust_modal_focus
    }

    fn active_tab_loan_preview_text(&self) -> (String, String, String) {
        let url = self.committed_address().to_owned();
        let title = self
            .active_view()
            .map(|v| v.title.clone())
            .filter(|t| !t.is_empty())
            .or_else(|| self.controller.active_tab().map(|t| t.title.clone()))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| tab_display_label("", &url));
        if let Some(reader) = self.active_reader_state()
            && !reader.loading
        {
            return (
                title,
                url,
                reader.markdown_for_copy(omasium_config::ReaderCopyFormat::Body),
            );
        }
        let source = self.build_reader_source_for_active_tab();
        let extracted =
            ReaderTabState::from_source(source, &self.config_manager.config().reader, false);
        let md = extracted.markdown_for_copy(omasium_config::ReaderCopyFormat::Body);
        (title, url, md)
    }

    pub(crate) fn open_lend_tab_modal_for_active(
        &mut self,
        client_label: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_id) = self.controller.active_tab_id() else {
            self.show_toast("No active tab to lend", window, cx);
            return;
        };
        if self.controller.is_private_workspace_active() {
            self.show_toast("Private tabs cannot be lent to external agents", window, cx);
            return;
        }
        let (title, url, raw_text) = self.active_tab_loan_preview_text();
        let origin = host_from_url(&url);
        let origin_display = if origin.is_empty() { url } else { origin };
        self.supervision.open_lend_tab_modal(
            tab_id,
            client_label.unwrap_or_else(|| "External CLI / MCP Client".to_owned()),
            title,
            origin_display,
            &raw_text,
        );
        self.chrome.open_overlay(OverlayKind::TrustModal);
        self.suspend_page_interaction(window, cx);
        self.trust_modal_focus.focus(window, cx);
        self.sync_broker_private_step();
        if let (Some(vid), Some(sender)) = (
            self.controller.active_view_id(),
            self.host.as_ref().map(LiveHost::sender),
        ) {
            let bridge = Arc::clone(&self.cdp_bridge);
            let view_raw = vid.raw();
            cx.spawn(async move |this, cx| {
                let fetched = cx
                    .background_executor()
                    .spawn(async move {
                        let val = bridge
                            .call(
                                &sender,
                                view_raw,
                                "Runtime.evaluate",
                                serde_json::json!({
                                    "expression": "document.body ? document.body.innerText : ''",
                                    "returnByValue": true
                                }),
                                None,
                                Duration::from_secs(2),
                            )
                            .ok()?;
                        val.pointer("/result/value")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    })
                    .await;
                if let Some(live_text) = fetched
                    && !live_text.trim().is_empty()
                {
                    let _ = this.update(cx, |shell, cx| {
                        shell
                            .supervision
                            .update_lend_tab_preview(tab_id, &live_text);
                        cx.notify();
                    });
                }
            })
            .detach();
        }
        cx.notify();
    }

    pub(crate) fn open_pairing_consent_modal(
        &mut self,
        client_label: String,
        requested_action: String,
        reason: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        let tab_id = self
            .controller
            .active_tab_id()
            .unwrap_or_else(|| TabId::from_ulid(omasium_core::Ulid::from_u128(1)));
        let url = self.committed_address().to_owned();
        let host = host_from_url(&url);
        let origin = if host.is_empty() { url } else { host };
        let decision_id = self.supervision.request_grant_modal(
            tab_id,
            client_label,
            requested_action,
            origin,
            reason,
        );
        self.chrome.open_overlay(OverlayKind::TrustModal);
        self.suspend_page_interaction(window, cx);
        self.trust_modal_focus.focus(window, cx);
        self.sync_broker_private_step();
        cx.notify();
        decision_id
    }

    pub(crate) fn enter_private_handoff_modal(
        &mut self,
        tab_id: TabId,
        origin: String,
        reason: omasium_omarchy::WaitingReason,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        let session_id = self
            .supervision
            .enter_private_handoff(tab_id, origin, reason);
        self.chrome.toast_message = None;
        self.chrome.open_overlay(OverlayKind::TrustModal);
        self.suspend_page_interaction(window, cx);
        self.trust_modal_focus.focus(window, cx);
        self.sync_broker_private_step();
        cx.notify();
        session_id
    }

    pub(crate) fn set_lend_modal_duration(
        &mut self,
        duration: LoanDuration,
        cx: &mut Context<Self>,
    ) {
        self.supervision.set_lend_duration(duration);
        cx.notify();
    }

    pub(crate) fn approve_trust_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let approved = self.supervision.approve_active_modal();
        if self.chrome.overlay == Some(OverlayKind::TrustModal) {
            self.chrome.overlay = None;
        }
        self.sync_broker_private_step();
        if let Some(sess) = approved {
            self.show_toast(
                format!("Approved {} · {}", sess.client_label, sess.state.summary()),
                window,
                cx,
            );
        }
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn deny_trust_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.supervision.deny_active_modal();
        if self.chrome.overlay == Some(OverlayKind::TrustModal) {
            self.chrome.overlay = None;
        }
        self.sync_broker_private_step();
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn take_over_agent_session(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.supervision.take_over_session(&session_id);
        if self.chrome.overlay == Some(OverlayKind::TrustModal)
            && self.supervision.active_modal.is_none()
        {
            self.chrome.overlay = None;
        }
        self.sync_broker_private_step();
        self.show_toast("You took over control (external agent paused)", window, cx);
        cx.notify();
    }

    pub(crate) fn hand_back_agent_session(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.supervision.hand_back_session(&session_id);
        self.sync_broker_private_step();
        self.show_toast("Handed control back to connected agent", window, cx);
        cx.notify();
    }

    pub(crate) fn disconnect_agent_session(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.supervision.disconnect_session(&session_id);
        if self.chrome.overlay == Some(OverlayKind::TrustModal)
            && self.supervision.active_modal.is_none()
        {
            self.chrome.overlay = None;
        }
        self.sync_broker_private_step();
        self.show_toast("Disconnected external agent session", window, cx);
        cx.notify();
    }

    pub(crate) fn disconnect_all_agent_sessions(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.supervision.disconnect_all();
        if self.chrome.overlay == Some(OverlayKind::TrustModal) {
            self.chrome.overlay = None;
        }
        self.sync_broker_private_step();
        self.show_toast("Revoked all connected external agents", window, cx);
        cx.notify();
    }

    fn handle_supervision_broker_action(
        &mut self,
        caller: &omasium_broker::CallerIdentity,
        req: &omasium_protocol::ActionRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> omasium_protocol::ActionResponse {
        match req.action.as_str() {
            "supervision.status" => {
                let sessions: Vec<_> = self
                    .supervision
                    .sessions()
                    .into_iter()
                    .map(|s| {
                        serde_json::json!({
                            "session_id": s.session_id,
                            "client_label": s.client_label,
                            "tab_id": s.tab_id.to_string(),
                            "origin": s.origin,
                            "state": s.state.state_label(),
                            "summary": s.state.summary(),
                        })
                    })
                    .collect();
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::json!({
                        "private_step_active": self.is_private_step_active(),
                        "bar_chip": self.supervision.bar_chip_state(),
                        "sessions": sessions,
                    }),
                )
            }
            "supervision.request_grant" => {
                let requested_action = req
                    .args
                    .get("requested_action")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("page.snapshot")
                    .to_owned();
                let reason = req
                    .args
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("External client requested scoped access to this tab.")
                    .to_owned();
                let caller_sum = caller.summary();
                let client_label = req
                    .args
                    .get("client_label")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .or(caller_sum.label)
                    .unwrap_or(caller_sum.id);
                let decision_id = self.open_pairing_consent_modal(
                    client_label,
                    requested_action,
                    reason,
                    window,
                    cx,
                );
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::json!({
                        "pending_decision": true,
                        "decision_id": decision_id,
                    }),
                )
            }
            "supervision.request_loan" => {
                let caller_sum = caller.summary();
                let client_label = req
                    .args
                    .get("client_label")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .or(caller_sum.label)
                    .or(Some(caller_sum.id));
                self.open_lend_tab_modal_for_active(client_label, window, cx);
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::json!({
                        "pending_decision": true,
                        "modal": "lend_tab",
                    }),
                )
            }
            "supervision.private_step_enter" => {
                if !caller.is_owner() {
                    return omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::Denied,
                        "owner_only_action",
                        "entering Private Hand-off requires owner authority",
                    );
                }
                let Some(tab_id) = self.controller.active_tab_id() else {
                    return omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::StaleTarget,
                        "no_active_tab",
                        "no active tab available for Private Hand-off",
                    );
                };
                let url = self.committed_address().to_owned();
                let host = host_from_url(&url);
                let origin = if host.is_empty() { url } else { host };
                let reason = match req.args.get("reason").and_then(serde_json::Value::as_str) {
                    Some("two_factor") | Some("2fa") => omasium_omarchy::WaitingReason::TwoFactor,
                    Some("passkey") => omasium_omarchy::WaitingReason::Passkey,
                    Some("payment") => omasium_omarchy::WaitingReason::Payment,
                    Some("captcha") => omasium_omarchy::WaitingReason::Captcha,
                    _ => omasium_omarchy::WaitingReason::PrivateHandoff,
                };
                let sid = self.enter_private_handoff_modal(tab_id, origin, reason, window, cx);
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::json!({
                        "session_id": sid,
                        "private_step_active": true,
                    }),
                )
            }
            "supervision.decision_approve" | "supervision.private_step_resume" => {
                if !caller.is_owner() {
                    return omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::Denied,
                        "human_decision_required",
                        "external clients cannot self-approve decisions or resume from Private Hand-off",
                    );
                }
                self.approve_trust_modal(window, cx);
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::json!({
                        "resolved": "approved",
                        "bar_chip": self.supervision.bar_chip_state(),
                    }),
                )
            }
            "supervision.decision_deny" => {
                if !caller.is_owner() {
                    return omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::Denied,
                        "human_decision_required",
                        "external clients cannot resolve broker trust decisions",
                    );
                }
                self.deny_trust_modal(window, cx);
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::json!({
                        "resolved": "denied",
                        "bar_chip": self.supervision.bar_chip_state(),
                    }),
                )
            }
            "loan.read" => {
                if self.is_private_step_active() {
                    return omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::Denied,
                        "private_step_suspended",
                        "loan reads are suspended during an active Private Step",
                    );
                }
                let tab_id = req
                    .target
                    .tab_id
                    .as_deref()
                    .and_then(|s| s.parse::<TabId>().ok())
                    .or_else(|| self.controller.active_tab_id());
                let Some(tid) = tab_id else {
                    return omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::StaleTarget,
                        "no_active_tab",
                        "no active tab available for loan.read",
                    );
                };
                match self.supervision.consume_loan_for_tab(tid) {
                    Some((loan_id, text, duration)) => omasium_protocol::ActionResponse::ok(
                        req,
                        serde_json::json!({
                            "loan_id": loan_id,
                            "duration": duration.label(),
                            "ttl_secs": duration.ttl_secs(),
                            "text": text,
                        }),
                    ),
                    None => omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::Denied,
                        "no_active_loan",
                        "no human-approved read-only loan exists for this tab",
                    ),
                }
            }
            _ => omasium_protocol::ActionResponse::err(
                req,
                omasium_protocol::ActionStatus::Unsupported,
                "unknown_supervision_action",
                "unsupported supervision action",
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_webauthn_request(
        &mut self,
        view_id: ViewId,
        request_id: String,
        frame_url: String,
        cross_origin: bool,
        permissions_policy_allowed: bool,
        request_json: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let request = match WebAuthnRequest::from_envelope_json(&request_json) {
            Ok(req) => req,
            Err(err) => {
                self.send_host_command(HostCommand::WebAuthnReject {
                    request_id,
                    view_id: view_id.raw(),
                    dom_error_name: err.dom_exception_name().to_owned(),
                    message: err.to_string(),
                });
                return;
            }
        };

        // W3C WebAuthn allows only one active ceremony per user agent at a time;
        // if only a dev preview is open, replace it cleanly.
        if let Some(existing) = self.passkey_session.as_ref() {
            if !existing.is_preview() {
                self.send_host_command(HostCommand::WebAuthnReject {
                    request_id,
                    view_id: view_id.raw(),
                    dom_error_name: "InvalidStateError".to_owned(),
                    message: "Another passkey ceremony is already in progress.".to_owned(),
                });
                return;
            }
            self.finish_passkey_modal(None, window, cx);
        }

        let tab = self.controller.tab_by_view(view_id);
        let profile_name = self.controller.active_profile_name();
        let is_private_window =
            self.controller.view_is_private(view_id) || tab.is_some_and(|t| t.is_private);
        let top_level_url = tab.map(|t| t.current_url.clone()).filter(|u| !u.is_empty());

        let frame = if cross_origin {
            let top = top_level_url.unwrap_or_else(|| frame_url.clone());
            TrustedFrameContext::iframe(
                top,
                frame_url,
                permissions_policy_allowed,
                permissions_policy_allowed,
            )
        } else {
            TrustedFrameContext {
                frame_url,
                top_level_url: None,
                permissions_policy_create: permissions_policy_allowed,
                permissions_policy_get: permissions_policy_allowed,
            }
        };

        let ctx = CeremonyContext::owner_top_level(profile_name, "")
            .with_frame(frame)
            .with_private_window(is_private_window);

        match PasskeyModalSession::start_live(request_id.clone(), view_id, ctx, request) {
            Ok(session) => {
                self.present_passkey_session(session, window, cx);
            }
            Err(err) => {
                self.send_host_command(HostCommand::WebAuthnReject {
                    request_id,
                    view_id: view_id.raw(),
                    dom_error_name: err.dom_exception_name().to_owned(),
                    message: err.to_string(),
                });
            }
        }
    }

    pub(crate) fn handle_webauthn_aborted(
        &mut self,
        view_id: ViewId,
        request_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let matches = self
            .passkey_session
            .as_ref()
            .is_some_and(|s| s.matches_request(view_id, request_id));
        if matches {
            if let Some(session) = self.passkey_session.as_mut() {
                session.abort_by_page();
            }
            self.finish_passkey_modal(None, window, cx);
        }
    }

    pub(crate) fn abort_passkey_for_view(
        &mut self,
        view_id: ViewId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let matches = self
            .passkey_session
            .as_ref()
            .is_some_and(|s| s.view_id() == Some(view_id));
        if matches {
            if let Some(session) = self.passkey_session.as_mut() {
                session.abort_by_page();
            }
            self.finish_passkey_modal(None, window, cx);
        }
    }

    pub(crate) fn abort_live_passkey_on_disconnect(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .passkey_session
            .as_ref()
            .is_some_and(|s| !s.is_preview())
        {
            if let Some(session) = self.passkey_session.as_mut() {
                session.abort_by_page();
            }
            self.finish_passkey_modal(None, window, cx);
        }
    }

    pub(crate) fn open_passkey_preview(
        &mut self,
        stage: PasskeyPreviewStage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let profile = self.controller.active_profile_name();
        let is_private = self.controller.active_tab().is_some_and(|t| t.is_private);
        match PasskeyModalSession::start_preview(profile, is_private, stage) {
            Ok(session) => {
                self.present_passkey_session(session, window, cx);
            }
            Err(err) => {
                self.show_toast(format!("Passkey preview error: {err}"), window, cx);
            }
        }
    }

    fn present_passkey_session(
        &mut self,
        session: PasskeyModalSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        self.address_editing = false;
        self.passkey_session = Some(session);
        self.chrome.open_overlay(OverlayKind::PasskeyModal);
        self.sync_broker_private_step();
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_overlay(cx));
        self.passkey_modal_focus.focus(window, cx);
        self.start_passkey_poll_loop(window, cx);
        cx.notify();
    }

    fn start_passkey_poll_loop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.passkey_poll_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let keep_running = this.update_in(cx, |shell, window, cx| {
                    let Some(session) = shell.passkey_session.as_mut() else {
                        return false;
                    };
                    if session.is_preview() {
                        return true;
                    }
                    let prev_phase = session.phase().clone();
                    let (should_close, cmd) = session.poll();
                    if should_close {
                        if let Some(s) = shell.passkey_session.as_mut() {
                            s.acknowledge_private_step_resume();
                        }
                        shell.finish_passkey_modal(cmd, window, cx);
                        return false;
                    }
                    if let Some(s) = shell.passkey_session.as_ref()
                        && s.phase() != &prev_phase
                    {
                        cx.notify();
                    }
                    true
                });
                if !matches!(keep_running, Ok(true)) {
                    break;
                }
            }
        }));
    }

    pub(crate) fn handle_passkey_modal_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(phase) = self.passkey_session.as_ref().map(|s| s.phase().clone()) else {
            return false;
        };
        let ks = &event.keystroke;
        match classify_passkey_key(&phase, &ks.key, ks.key_char.as_deref(), ks.modifiers) {
            PasskeyKeyAction::Cancel => {
                self.cancel_passkey_modal(window, cx);
                true
            }
            PasskeyKeyAction::SubmitPin => {
                self.submit_passkey_pin(window, cx);
                true
            }
            PasskeyKeyAction::PinBackspace => {
                if let Some(session) = self.passkey_session.as_mut()
                    && session.pop_pin_char()
                {
                    cx.notify();
                }
                true
            }
            PasskeyKeyAction::PinClear => {
                if let Some(session) = self.passkey_session.as_mut() {
                    session.clear_pin();
                    cx.notify();
                }
                true
            }
            PasskeyKeyAction::PinAppend(text) => {
                if let Some(session) = self.passkey_session.as_mut()
                    && session.push_pin_text(&text)
                {
                    cx.notify();
                }
                true
            }
            PasskeyKeyAction::AccountPrev => {
                if let Some(session) = self.passkey_session.as_mut()
                    && session.step_account(true)
                {
                    cx.notify();
                }
                true
            }
            PasskeyKeyAction::AccountNext => {
                if let Some(session) = self.passkey_session.as_mut()
                    && session.step_account(false)
                {
                    cx.notify();
                }
                true
            }
            PasskeyKeyAction::AccountConfirm => {
                self.confirm_passkey_account(window, cx);
                true
            }
            PasskeyKeyAction::Retry => {
                self.retry_passkey_modal(window, cx);
                true
            }
            PasskeyKeyAction::Ignored => false,
        }
    }

    pub(crate) fn submit_passkey_pin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.passkey_session.as_mut() else {
            return;
        };
        let (should_close, cmd) = session.submit_pin();
        if should_close {
            session.acknowledge_private_step_resume();
            self.finish_passkey_modal(cmd, window, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn select_passkey_account(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.passkey_session.as_mut() else {
            return;
        };
        let (should_close, cmd) = session.select_account_index(index);
        if should_close {
            session.acknowledge_private_step_resume();
            self.finish_passkey_modal(cmd, window, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn confirm_passkey_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.passkey_session.as_mut() else {
            return;
        };
        let (should_close, cmd) = session.confirm_selected_account();
        if should_close {
            session.acknowledge_private_step_resume();
            self.finish_passkey_modal(cmd, window, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn retry_passkey_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.passkey_session.as_mut() else {
            return;
        };
        match session.retry() {
            Ok(()) => {
                self.passkey_modal_focus.focus(window, cx);
                cx.notify();
            }
            Err(err) => {
                self.show_toast(format!("Unable to retry passkey: {err}"), window, cx);
            }
        }
    }

    pub(crate) fn cancel_passkey_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cmd = self
            .passkey_session
            .as_mut()
            .and_then(PasskeyModalSession::cancel_by_user);
        self.finish_passkey_modal(cmd, window, cx);
    }

    pub(crate) fn fallback_passkey_to_chromium(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_preview = self
            .passkey_session
            .as_ref()
            .is_some_and(PasskeyModalSession::is_preview);
        let cmd = self
            .passkey_session
            .as_mut()
            .and_then(PasskeyModalSession::request_chromium_fallback);
        self.finish_passkey_modal(cmd, window, cx);
        if was_preview {
            self.show_toast("Fallback to Chromium WebAuthn dialog requested", window, cx);
        }
    }

    fn cancel_passkey_if_active(&mut self) {
        if self.passkey_session.is_some() {
            let cmd = self
                .passkey_session
                .as_mut()
                .and_then(PasskeyModalSession::cancel_by_user);
            self.passkey_poll_task = None;
            self.passkey_session = None;
            if let Some(cmd) = cmd {
                self.send_host_command(cmd);
            }
            if self.chrome.overlay == Some(OverlayKind::PasskeyModal) {
                self.chrome.overlay = None;
            }
            self.sync_broker_private_step();
        }
    }

    fn finish_passkey_modal(
        &mut self,
        cmd: Option<HostCommand>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.passkey_poll_task = None;
        self.passkey_session = None;
        if let Some(cmd) = cmd {
            self.send_host_command(cmd);
        }
        if self.chrome.overlay == Some(OverlayKind::PasskeyModal) {
            self.chrome.overlay = None;
        }
        self.sync_broker_private_step();
        if self.active_view().is_some() && !self.is_active_tab_in_reader() {
            if !self
                .page_input
                .update(cx, |p, cx| p.resume_from_overlay(window, cx))
            {
                self.focus_page(window, cx);
            }
        } else {
            self.focus_page(window, cx);
        }
        cx.notify();
    }

    // -------------------------------------------------------------------------
    // Wave 2 · Native GPUI Vault Autofill, Live RAM Engine & MV3 Extensions
    // -------------------------------------------------------------------------

    pub(crate) fn active_vault_session(&self) -> Option<&VaultPickerSession> {
        self.vault_session.as_ref()
    }

    pub(crate) fn vault_modal_focus(&self) -> &FocusHandle {
        &self.vault_modal_focus
    }

    pub(crate) fn open_vault_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.chrome.overlay == Some(OverlayKind::VaultPicker) {
            self.close_vault_picker(window, cx);
            return;
        }
        let committed_url = self.committed_address().to_owned();
        let profile_name = self.controller.active_profile_name();
        let is_private = self.controller.is_private_workspace_active();
        let vault_cfg = self.config_manager.config().vault.clone();
        let session = VaultPickerSession::evaluate_for_page(
            &committed_url,
            &profile_name,
            is_private,
            &vault_cfg,
        );
        self.vault_session = Some(session);
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        self.address_editing = false;
        self.cancel_passkey_if_active();
        self.chrome.open_overlay(OverlayKind::VaultPicker);
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_overlay(cx));
        self.vault_modal_focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn close_vault_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.vault_session = None;
        if self.chrome.overlay == Some(OverlayKind::VaultPicker) {
            self.dismiss_overlay(None, window, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn step_vault_picker_selection(&mut self, reverse: bool, cx: &mut Context<Self>) {
        if let Some(session) = self.vault_session.as_mut() {
            session.step_selection(reverse);
            cx.notify();
        }
    }

    pub(crate) fn confirm_vault_autofill_selected(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let idx = self.vault_session.as_ref().map_or(0, |s| s.selected);
        self.confirm_vault_autofill_index(idx, window, cx);
    }

    pub(crate) fn confirm_vault_autofill_index(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.vault_session.as_mut() else {
            return;
        };
        session.selected = idx;
        let Some(matched) = session.selected_credential().cloned() else {
            return;
        };
        let Some(view_id) = self.controller.active_view_id() else {
            self.close_vault_picker(window, cx);
            return;
        };
        let username = matched.credential.username.clone();
        let password = matched.credential.password.expose_secret().to_owned();
        let title = matched.credential.title.clone();
        self.send_host_command(HostCommand::FillVaultCredentials {
            view_id: view_id.raw(),
            username,
            password,
            submit: false,
        });
        self.close_vault_picker(window, cx);
        self.show_toast(format!("Filled credentials for {title}"), window, cx);
    }

    pub(crate) fn copy_vault_totp(&mut self, item_id: &str, cx: &mut Context<Self>) {
        let vault_cfg = self.config_manager.config().vault.clone();
        let result = self
            .vault_session
            .as_ref()
            .map(|s| s.fetch_totp_for_item(item_id, &vault_cfg));
        match result {
            Some(Ok(Some((code, clear_secs)))) => {
                let expected_code = code.clone();
                cx.write_to_clipboard(ClipboardItem::new_string(code));
                if let Some(session) = self.vault_session.as_mut() {
                    session.notice = Some(if clear_secs > 0 {
                        format!("TOTP copied (auto-clears in {clear_secs}s)")
                    } else {
                        "TOTP copied to clipboard".to_owned()
                    });
                }
                if clear_secs > 0 {
                    cx.spawn(async move |_this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_secs(clear_secs))
                            .await;
                        cx.update(|cx| {
                            if cx
                                .read_from_clipboard()
                                .and_then(|item| item.text())
                                .as_deref()
                                == Some(expected_code.as_str())
                            {
                                cx.write_to_clipboard(ClipboardItem::new_string(String::new()));
                            }
                        });
                    })
                    .detach();
                }
                cx.notify();
            }
            Some(Ok(None)) => {
                if let Some(session) = self.vault_session.as_mut() {
                    session.notice = Some("No TOTP code configured on this item".to_owned());
                }
                cx.notify();
            }
            Some(Err(err)) => {
                if let Some(session) = self.vault_session.as_mut() {
                    session.notice = Some(format!("TOTP error: {err}"));
                }
                cx.notify();
            }
            None => {}
        }
    }

    pub(crate) fn set_memory_preset(
        &mut self,
        preset: omasium_ram::MemoryPreset,
        cx: &mut Context<Self>,
    ) {
        self.controller.set_memory_preset(preset);
        cx.notify();
    }

    pub(crate) fn freeze_idle_tabs_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (count, effects) = self.controller.freeze_idle_tabs_now();
        self.apply_engine_effects(effects, window, cx);
        if count == 0 {
            self.show_toast("No unprotected idle tabs to freeze", window, cx);
        } else {
            self.show_toast(
                format!("Froze {count} idle tab(s) · click any to wake with zero reload"),
                window,
                cx,
            );
        }
        cx.notify();
    }

    pub(crate) fn tick_ram_engine(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (effects, report) = self.controller.tick_ram_engine();
        if !effects.is_empty() {
            self.apply_engine_effects(effects, window, cx);
        }
        if let Some(rep) = report
            && (!rep.freeze_requested.is_empty()
                || !rep.hibernation_requested.is_empty()
                || rep.pressure.changed)
        {
            cx.notify();
        } else if self.right_panel.open
            && self.right_panel.active_surface == RightPanelSurface::Tab(PanelTab::About)
        {
            cx.notify();
        }
    }

    pub(crate) fn sync_extensions_for_active_profile(&mut self) {
        let profile_key = self.controller.active_profile_name();
        self.extensions_manager.switch_profile(&profile_key);
    }

    pub(crate) fn install_extension_from_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controller.is_private_workspace_active() {
            self.show_toast("Extensions are disabled in Private workspaces", window, cx);
            return;
        }
        self.sync_extensions_for_active_profile();
        let raw_path = self.extension_path_input.read(cx).value().to_string();
        match self.extensions_manager.install_from_path(&raw_path) {
            Ok(label) => {
                self.extension_path_input.update(cx, |input, cx| {
                    input.set_value(String::new(), window, cx);
                });
                self.show_toast(
                    format!("Installed extension {label} · click Apply to load in engine"),
                    window,
                    cx,
                );
            }
            Err(err) => {
                self.show_toast(err, window, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn toggle_extension_enabled(&mut self, id: &str, cx: &mut Context<Self>) {
        self.sync_extensions_for_active_profile();
        let _ = self.extensions_manager.toggle_enabled(id);
        cx.notify();
    }

    pub(crate) fn toggle_extension_pinned(&mut self, id: &str, cx: &mut Context<Self>) {
        self.sync_extensions_for_active_profile();
        let _ = self.extensions_manager.toggle_pinned(id);
        cx.notify();
    }

    pub(crate) fn cycle_extension_site_access(&mut self, id: &str, cx: &mut Context<Self>) {
        self.sync_extensions_for_active_profile();
        let active_host = host_from_url(self.committed_address());
        let host_opt = (!active_host.is_empty()).then_some(active_host.as_str());
        let _ = self.extensions_manager.cycle_site_access(id, host_opt);
        cx.notify();
    }

    pub(crate) fn remove_extension(&mut self, id: &str, cx: &mut Context<Self>) {
        self.sync_extensions_for_active_profile();
        let _ = self.extensions_manager.remove(id);
        cx.notify();
    }

    pub(crate) fn restart_engine_for_extensions(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_extensions_for_active_profile();
        self.shutdown_all_views(window, cx);
        self.extensions_manager.clear_restart_required();
        let page = self.controller.active_page();
        self.navigate_to(page, window, cx);
        self.show_toast("Engine relaunched with updated extensions", window, cx);
        cx.notify();
    }

    pub(crate) fn activate_pinned_extension(
        &mut self,
        _id: &str,
        popup_url: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(url) = popup_url
            && let Some(page) = Page::resolve(url)
        {
            self.navigate_to(page, window, cx);
            return;
        }
        self.open_right_panel_tab(PanelTab::About, window, cx);
    }

    fn apply_broker_ui_effects(
        &mut self,
        fx: BrokerUiEffects,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !fx.engine_effects.is_empty() {
            self.apply_engine_effects(fx.engine_effects, window, cx);
            self.sync_active_native_page(window, cx);
            self.sync_note_editor_for_active_tab(window, cx);
        }
        for cmd in fx.host_commands {
            self.send_host_command(cmd);
        }
        for vid in fx.sync_mpris_views {
            self.sync_mpris_for_view(vid);
        }
        if fx.panel_changed && self.right_panel.open {
            if self.right_panel.active_tab == PanelTab::Note {
                self.sync_note_editor_for_active_tab(window, cx);
            } else if self.right_panel.active_tab == PanelTab::Agent {
                self.ensure_agent_started_if_active(window, cx);
            }
        }
        if fx.save_session {
            self.controller.save_session_snapshot();
        }
        if let Some(scope) = fx.open_archive_scope {
            self.open_archive_at_scope(scope, window, cx);
        }
        if let Some(msg) = fx.toast {
            self.show_toast(msg, window, cx);
        }
    }

    fn handle_mpris_command(
        &mut self,
        cmd: MprisCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match cmd {
            MprisCommand::Raise => {
                window.activate_window();
            }
            MprisCommand::Quit => {
                self.quit_window(window, cx);
            }
            MprisCommand::Play { tab_id } => {
                if let Some(vid) = self.controller.tab(tab_id).and_then(|t| t.view_id) {
                    let cmd = self.controller.set_view_muted(vid, false);
                    self.send_host_command(cmd);
                    self.sync_mpris_for_view(vid);
                    cx.notify();
                }
            }
            MprisCommand::Pause { tab_id } | MprisCommand::Stop { tab_id } => {
                if let Some(vid) = self.controller.tab(tab_id).and_then(|t| t.view_id) {
                    let cmd = self.controller.set_view_muted(vid, true);
                    self.send_host_command(cmd);
                    self.sync_mpris_for_view(vid);
                    cx.notify();
                }
            }
            MprisCommand::PlayPause { tab_id } => {
                if let Some(vid) = self.controller.tab(tab_id).and_then(|t| t.view_id) {
                    self.toggle_view_mute(vid, cx);
                }
            }
            MprisCommand::Next { tab_id } | MprisCommand::Previous { tab_id } => {
                self.activate_tab_by_id(tab_id, window, cx);
            }
        }
    }

    pub(crate) fn sync_mpris_for_view(&self, view_id: ViewId) {
        self.mpris.sync_view(&self.controller, view_id);
    }

    pub(crate) fn remove_mpris_for_view(&self, view_id: ViewId) {
        if let Some(tab) = self.controller.state().tab_by_view(view_id) {
            self.mpris.remove_tab(tab.id);
        }
    }

    pub(crate) fn clear_all_mpris(&self) {
        self.mpris.clear_all();
    }

    pub(crate) fn schedule_download_pill_expiry(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let linger_secs = self.config_manager.config().downloads.pill_linger_secs;
        let wait = Duration::from_secs(linger_secs) + Duration::from_millis(60);
        self.download_pill_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |_, cx| {
                cx.notify();
            });
        }));
    }

    // -------------------------------------------------------------------------
    // Focus Region Tracking & `F6` / `Shift+F6` Focus Cycling (`BWB-1515`)
    // -------------------------------------------------------------------------

    pub(crate) fn is_right_panel_text_focused(&self, window: &Window, cx: &App) -> bool {
        self.note_textarea.focus_handle(cx).is_focused(window)
            || self.read_filter.focus_handle(cx).is_focused(window)
            || self.saved_filter.focus_handle(cx).is_focused(window)
            || self
                .bookmark_folder_input
                .focus_handle(cx)
                .is_focused(window)
            || self.history_filter.focus_handle(cx).is_focused(window)
            || self.downloads_filter.focus_handle(cx).is_focused(window)
            || self.zap_selector_input.focus_handle(cx).is_focused(window)
            || self
                .extension_path_input
                .focus_handle(cx)
                .is_focused(window)
            || self.find_input.focus_handle(cx).is_focused(window)
            || self.agent_focus.is_focused(window)
            || self.right_panel_focus.is_focused(window)
    }

    pub(crate) fn mark_focus_in_left_rail(&mut self, cx: &mut Context<Self>) {
        self.focus_region = FocusRegion::LeftRail;
        cx.notify();
    }

    pub(crate) fn mark_focus_in_right_panel(&mut self, cx: &mut Context<Self>) {
        self.focus_region = FocusRegion::RightPanel;
        cx.notify();
    }

    fn focus_right_panel_surface(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_region = FocusRegion::RightPanel;
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_address(cx));
        match self.right_panel.active_surface {
            RightPanelSurface::Tab(PanelTab::Note)
                if self.right_panel.note_current_key.is_some() =>
            {
                self.note_textarea
                    .update(cx, |area, cx| area.focus(window, cx));
            }
            RightPanelSurface::Tab(PanelTab::Read) => {
                self.read_filter
                    .update(cx, |input, cx| input.focus(window, cx));
            }
            RightPanelSurface::Tab(PanelTab::Saved) => {
                self.saved_filter
                    .update(cx, |input, cx| input.focus(window, cx));
            }
            RightPanelSurface::History => {
                self.history_filter
                    .update(cx, |input, cx| input.focus(window, cx));
            }
            RightPanelSurface::Downloads => {
                self.downloads_filter
                    .update(cx, |input, cx| input.focus(window, cx));
            }
            RightPanelSurface::Tab(PanelTab::Agent) => {
                self.agent_focus.focus(window, cx);
            }
            _ => {
                self.right_panel_focus.focus(window, cx);
            }
        }
        cx.notify();
    }

    fn cycle_focus(&mut self, reverse: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.chrome.overlay.is_some() {
            return;
        }
        let layout = self.chrome_layout(window);
        let next = cycle_focus_region(
            self.focus_region,
            reverse,
            layout.rail_presentation.is_open(),
            layout.right_panel_presentation,
        );
        self.focus_region = next;
        match next {
            FocusRegion::LeftRail => {
                self.suspend_page_interaction(window, cx);
                self.page_input
                    .update(cx, |p, cx| p.suspend_for_address(cx));
                self.rail_focus.focus(window, cx);
            }
            FocusRegion::Page => {
                self.focus_page(window, cx);
            }
            FocusRegion::RightPanel => {
                self.focus_right_panel_surface(window, cx);
            }
        }
        cx.notify();
    }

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

    fn tab_url_and_title_for_reader(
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
    fn build_fallback_reader_source_for_tab(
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

    fn build_reader_source_for_active_tab(&self) -> ReaderSource {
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

    fn is_live_http_url(url: &str) -> bool {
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

    fn request_reader_figures_for_tab(&mut self, tab_id: TabId, view_id: Option<ViewId>) {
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

    fn enter_reader_mode_with_view(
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

    fn schedule_dom_snapshot_timeout(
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

    fn handle_dom_snapshot_timeout(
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

    fn complete_snapshot_ready(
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

    fn complete_snapshot_fallback(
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

    fn apply_reader_kinetic_events(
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

    fn step_reader_scroll_inertia(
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

    fn ensure_reader_scroll_inertia_task(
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

    fn dispatch_live_reader_snapshot_for_tab(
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

    fn persist_reading_list_extract_result(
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

    fn default_bookmarks_html_path(&self) -> PathBuf {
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

    // -------------------------------------------------------------------------
    // Right Panel Controls, Resize, Maximize, Shield, Saved & Notes (`BWB-1512..1520`)
    // -------------------------------------------------------------------------

    pub(crate) fn cached_vault_summary(&self) -> String {
        let backend = self.config_manager.config().vault.backend;
        if self.vault_summary_cache.0 == backend {
            self.vault_summary_cache.1.clone()
        } else {
            vault_placeholder_summary(backend)
        }
    }

    pub(crate) fn refresh_vault_summary_async(&mut self, cx: &mut Context<Self>) {
        if self.vault_probe_inflight {
            return;
        }
        let vault_cfg = self.config_manager.config().vault.clone();
        let backend = vault_cfg.backend;
        self.vault_probe_inflight = true;
        cx.spawn(async move |this, cx| {
            let summary = cx
                .background_executor()
                .spawn(async move { vault_about_summary(&vault_cfg) })
                .await;
            let _ = this.update(cx, |shell, cx| {
                shell.vault_probe_inflight = false;
                if shell.config_manager.config().vault.backend == backend {
                    shell.vault_summary_cache = (backend, summary);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn toggle_right_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        let opened = self.right_panel.toggle();
        if opened {
            self.chrome.ultra_narrow_active_side = UltraNarrowSide::RightPanel;
            match self.right_panel.active_surface {
                RightPanelSurface::Tab(PanelTab::About) => {
                    self.refresh_vault_summary_async(cx);
                }
                RightPanelSurface::Tab(PanelTab::Note) => {
                    self.sync_note_editor_for_active_tab(window, cx);
                }
                RightPanelSurface::Tab(PanelTab::Agent) => {
                    self.ensure_agent_started_if_active(window, cx);
                }
                _ => {}
            }
        } else if self.focus_region == FocusRegion::RightPanel {
            self.focus_page(window, cx);
        }
        self.suspend_page_interaction(window, cx);
        cx.notify();
    }

    pub(crate) fn close_right_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.right_panel.close();
        if self.focus_region == FocusRegion::RightPanel {
            self.focus_page(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn open_right_panel_tab(
        &mut self,
        tab: PanelTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.chrome.ultra_narrow_active_side = UltraNarrowSide::RightPanel;
        self.right_panel.open_tab(tab);
        if tab == PanelTab::About {
            self.refresh_vault_summary_async(cx);
        } else if tab == PanelTab::Note {
            self.sync_note_editor_for_active_tab(window, cx);
        } else if tab == PanelTab::Agent {
            self.ensure_agent_started_if_active(window, cx);
        }
        self.focus_right_panel_surface(window, cx);
    }

    pub(crate) fn toggle_right_panel_maximize(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.chrome.ultra_narrow_active_side = UltraNarrowSide::RightPanel;
        let maximized = self.right_panel.toggle_maximize();
        match self.right_panel.active_surface {
            RightPanelSurface::Tab(PanelTab::Note) => {
                self.sync_note_editor_for_active_tab(window, cx);
            }
            RightPanelSurface::Tab(PanelTab::Agent) => {
                self.ensure_agent_started_if_active(window, cx);
            }
            _ => {}
        }
        if maximized {
            self.focus_right_panel_surface(window, cx);
        }
        let layout = self.chrome_layout(window);
        let theme = cx.global::<Theme>().clone();
        self.agent_tab.resize_for_pixels(
            layout.effective_right_panel_width,
            f32::from(window.viewport_size().height),
            theme.size,
        );
        cx.notify();
    }

    /// `Ctrl+Alt+N`: Open Right Panel directly to `Note` and focus editor; press again
    /// while inside the Note editor to close (`docs/right-panel.md` §6).
    fn open_or_toggle_note_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.right_panel.open
            && self.right_panel.active_surface == RightPanelSurface::Tab(PanelTab::Note)
            && self.note_textarea.focus_handle(cx).is_focused(window)
        {
            self.close_right_panel(window, cx);
            return;
        }
        self.open_right_panel_tab(PanelTab::Note, window, cx);
    }

    pub(crate) fn clear_read_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.right_panel.read_status_filter = None;
        self.read_filter
            .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        cx.notify();
    }

    pub(crate) fn clear_history_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.history_filter
            .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        cx.notify();
    }

    pub(crate) fn clear_downloads_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.downloads_filter
            .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        cx.notify();
    }

    pub(crate) fn filter_history_by_host(
        &mut self,
        host: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.history_filter
            .update(cx, |input, cx| input.set_value(host, window, cx));
        cx.notify();
    }

    pub(crate) fn select_right_panel_surface(
        &mut self,
        surface: RightPanelSurface,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.right_panel.select_surface(surface);
        match surface {
            RightPanelSurface::Tab(PanelTab::About) => {
                self.refresh_vault_summary_async(cx);
            }
            RightPanelSurface::Tab(PanelTab::Note) => {
                self.sync_note_editor_for_active_tab(window, cx);
            }
            RightPanelSurface::Tab(PanelTab::Agent) => {
                self.ensure_agent_started_if_active(window, cx);
            }
            _ => {}
        }
        self.focus_right_panel_surface(window, cx);
    }

    pub(crate) fn open_right_panel_downloads(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        if self.right_panel.is_downloads_open() {
            self.close_right_panel(window, cx);
            return;
        }
        self.chrome.ultra_narrow_active_side = UltraNarrowSide::RightPanel;
        self.right_panel.open_downloads();
        self.focus_right_panel_surface(window, cx);
    }

    pub(crate) fn finish_right_panel_resize(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.right_panel.resize_drag.take().is_some() {
            self.flush_pending_drag_resize(window, cx);
            cx.notify();
            true
        } else {
            false
        }
    }

    pub(crate) fn sync_color_scheme_to_host(&mut self, cx: &App) {
        let theme = cx.global::<Theme>();
        let next = (theme.is_dark(), theme.background & 0x00FF_FFFF);
        if self.last_synced_color_scheme == Some(next) {
            return;
        }
        if let Some(host) = &self.host {
            host.set_color_scheme(next.0, next.1);
            self.last_synced_color_scheme = Some(next);
        }
    }

    pub(crate) fn open_download_file(
        &mut self,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(err) = open_path_with_xdg(std::path::Path::new(&path)) {
            self.show_toast(err, window, cx);
        }
    }

    pub(crate) fn reveal_download_folder(
        &mut self,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(err) = reveal_path_in_folder(std::path::Path::new(&path)) {
            self.show_toast(err, window, cx);
        }
    }

    pub(crate) fn copy_text_with_toast(
        &mut self,
        text: String,
        toast: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if text.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.show_toast(toast, window, cx);
    }

    pub(crate) fn begin_right_panel_resize(&mut self, start_x: f32, cx: &mut Context<Self>) {
        self.right_panel.resize_coalescer.reset();
        self.right_panel.resize_drag = Some((start_x, self.right_panel.width));
        cx.notify();
    }

    pub(crate) fn set_active_shield_mode(
        &mut self,
        mode: ShieldMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host = host_from_url(self.committed_address());
        if host.is_empty() {
            return;
        }
        let wire_mode = store_to_wire_shield_mode(mode);
        let cmd = self.controller.set_host_shield_mode(&host, wire_mode);
        self.invalidate_chrome_flags_cache();
        self.send_host_command(cmd);
        self.show_toast(format!("Shield for {host}: {}", mode.as_str()), window, cx);
    }

    pub(crate) fn allow_shield_host_on_active(
        &mut self,
        blocked_host: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let site = host_from_url(self.committed_address());
        if site.is_empty() || blocked_host.trim().is_empty() {
            return;
        }
        let cmd = self.controller.allow_shield_host(&blocked_host, &site);
        self.send_host_command(cmd);
        if let Some(query_cmd) = self.controller.query_shield_log_active() {
            self.send_host_command(query_cmd);
        }
        self.show_toast(format!("Allowed {blocked_host} on {site}"), window, cx);
    }

    pub(crate) fn zap_selector_on_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selector = self.zap_selector_input.read(cx).value().trim().to_owned();
        if selector.is_empty() {
            self.show_toast("Enter a CSS selector to zap", window, cx);
            return;
        }
        if let Some(cmd) = self.controller.zap_selector_active(&selector) {
            self.send_host_command(cmd);
            self.zap_selector_input
                .update(cx, |input, cx| input.set_value(String::new(), window, cx));
            self.show_toast(format!("Zapped `{selector}`"), window, cx);
        } else {
            self.show_toast("Element Zapper requires an active web tab", window, cx);
        }
    }

    pub(crate) fn undo_zap_on_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(cmd) = self.controller.undo_zap_selector_active() {
            self.send_host_command(cmd);
            self.show_toast("Undid last Element Zapper rule", window, cx);
        }
    }

    pub(crate) fn query_active_shield_log(&mut self, cx: &mut Context<Self>) {
        if let Some(cmd) = self.controller.query_shield_log_active() {
            self.send_host_command(cmd);
            cx.notify();
        }
    }

    pub(crate) fn pause_download_by_id(&mut self, download_id: u32, cx: &mut Context<Self>) {
        let cmd = self.controller.pause_download(download_id);
        self.send_host_command(cmd);
        cx.notify();
    }

    pub(crate) fn resume_download_by_id(&mut self, download_id: u32, cx: &mut Context<Self>) {
        let cmd = self.controller.resume_download(download_id);
        self.send_host_command(cmd);
        cx.notify();
    }

    pub(crate) fn cancel_download_by_id(&mut self, download_id: u32, cx: &mut Context<Self>) {
        let cmd = self.controller.cancel_download(download_id);
        self.send_host_command(cmd);
        cx.notify();
    }

    pub(crate) fn copy_download_path(
        &mut self,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if path.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(path));
        self.show_toast("Copied download path", window, cx);
    }

    pub(crate) fn dismiss_download_pill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.controller.dismiss_download_pill();
        if self.chrome.overlay == Some(OverlayKind::DownloadPopover) {
            self.dismiss_overlay(None, window, cx);
        }
        cx.notify();
    }

    pub(crate) fn toggle_view_mute(&mut self, view_id: ViewId, cx: &mut Context<Self>) {
        let next = !self.controller.view_audio_state(view_id).muted;
        let cmd = self.controller.set_view_muted(view_id, next);
        self.send_host_command(cmd);
        self.sync_mpris_for_view(view_id);
        cx.notify();
    }

    pub(crate) fn toggle_active_tab_mute(&mut self, cx: &mut Context<Self>) {
        let Some(vid) = self.controller.active_view_id() else {
            return;
        };
        let Some(cmd) = self.controller.toggle_active_tab_mute() else {
            return;
        };
        let muted = self.controller.view_audio_state(vid).muted;
        self.send_host_command(cmd);
        self.sync_mpris_for_view(vid);
        self.show_toast_bg(if muted { "Muted tab" } else { "Unmuted tab" }, cx);
    }

    pub(crate) fn toggle_overlay(
        &mut self,
        kind: OverlayKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_overlay(kind, window, cx);
    }

    pub(crate) fn open_archive(
        &mut self,
        scope: ArchiveScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_passkey_if_active();
        self.chrome.overlay = None;
        self.open_archive_at_scope(scope, window, cx);
    }

    pub(crate) fn set_saved_tag_filter(&mut self, tag: Option<String>, cx: &mut Context<Self>) {
        self.right_panel.saved_tag_filter = tag;
        cx.notify();
    }

    pub(crate) fn delete_bookmark_by_id(&mut self, id: Ulid, cx: &mut Context<Self>) {
        let now_ms = self.now_wall_ms();
        if self.right_panel.editing_bookmark_folder_id == Some(id) {
            self.right_panel.editing_bookmark_folder_id = None;
        }
        if let Some(store) = self.controller.store_mut() {
            let _ = store.soft_delete_bookmark(id, now_ms);
        }
        self.sync_manager
            .record_bookmark_delete(&id.to_string(), now_ms);
        cx.notify();
    }

    pub(crate) fn toggle_new_bookmark_folder_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.right_panel.creating_bookmark_folder {
            self.cancel_new_bookmark_folder_input(window, cx);
        } else {
            self.open_new_bookmark_folder_input(window, cx);
        }
    }

    pub(crate) fn open_new_bookmark_folder_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.right_panel.creating_bookmark_folder = true;
        self.right_panel.new_bookmark_folder_error = None;
        self.bookmark_folder_input.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn cancel_new_bookmark_folder_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.right_panel.creating_bookmark_folder = false;
        self.right_panel.new_bookmark_folder_error = None;
        self.bookmark_folder_input
            .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        self.right_panel_focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn submit_new_bookmark_folder(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw = self
            .bookmark_folder_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        match self.controller.create_bookmark_folder(&raw) {
            Ok(folder) => {
                self.right_panel.creating_bookmark_folder = false;
                self.right_panel.new_bookmark_folder_error = None;
                self.right_panel.collapsed_bookmark_folders.remove(&folder);
                self.bookmark_folder_input
                    .update(cx, |input, cx| input.set_value(String::new(), window, cx));
                self.right_panel_focus.focus(window, cx);
                self.show_toast(format!("Created bookmark folder \"{folder}\""), window, cx);
            }
            Err(err) => {
                self.right_panel.new_bookmark_folder_error = Some(err);
                cx.notify();
            }
        }
    }

    pub(crate) fn toggle_bookmark_folder_collapsed(
        &mut self,
        folder_path: String,
        cx: &mut Context<Self>,
    ) {
        if !self
            .right_panel
            .collapsed_bookmark_folders
            .remove(&folder_path)
        {
            self.right_panel
                .collapsed_bookmark_folders
                .insert(folder_path);
        }
        cx.notify();
    }

    pub(crate) fn toggle_bookmark_folder_picker(&mut self, id: Ulid, cx: &mut Context<Self>) {
        if self.right_panel.editing_bookmark_folder_id == Some(id) {
            self.right_panel.editing_bookmark_folder_id = None;
        } else {
            self.right_panel.editing_bookmark_folder_id = Some(id);
            self.right_panel.editing_active_bookmark_folder = false;
        }
        cx.notify();
    }

    pub(crate) fn move_bookmark_to_folder(
        &mut self,
        id: Ulid,
        folder: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if self.controller.move_bookmark_to_folder(id, folder).is_ok() {
            self.right_panel.editing_bookmark_folder_id = None;
            self.right_panel.editing_active_bookmark_folder = false;
            if let Some(f) = folder {
                self.right_panel.collapsed_bookmark_folders.remove(f);
            }
            let msg = match folder {
                Some(f) => format!("Moved bookmark to \"{f}\""),
                None => "Moved bookmark to Unfiled".into(),
            };
            self.show_toast_bg(&msg, cx);
            cx.notify();
        }
    }

    pub(crate) fn save_active_bookmark_in_folder(
        &mut self,
        folder: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if self.controller.save_active_bookmark_in_folder(folder) {
            if let Some(f) = folder {
                self.right_panel.collapsed_bookmark_folders.remove(f);
            }
            let msg = match folder {
                Some(f) => format!("Saved bookmark in \"{f}\""),
                None => "Saved to Bookmarks".into(),
            };
            self.show_toast_bg(&msg, cx);
            cx.notify();
        }
    }

    pub(crate) fn delete_bookmark_folder(&mut self, folder_path: &str, cx: &mut Context<Self>) {
        if let Ok(moved) = self.controller.delete_bookmark_folder(folder_path) {
            self.right_panel
                .collapsed_bookmark_folders
                .remove(folder_path);
            if self.right_panel.saved_tag_filter.as_deref() == Some(folder_path) {
                self.right_panel.saved_tag_filter = None;
            }
            let msg = if moved == 0 {
                format!("Removed folder \"{folder_path}\"")
            } else {
                format!(
                    "Removed folder \"{folder_path}\" ({moved} {} kept in Unfiled)",
                    if moved == 1 { "bookmark" } else { "bookmarks" }
                )
            };
            self.show_toast_bg(&msg, cx);
            cx.notify();
        }
    }

    // -------------------------------------------------------------------------
    // Owner-Only Notes (`BWB-1520`)
    // -------------------------------------------------------------------------

    pub(crate) fn set_note_scope(
        &mut self,
        scope: NoteScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.right_panel.note_scope != scope {
            self.right_panel.note_scope = scope;
            self.sync_note_editor_for_active_tab(window, cx);
        }
    }

    pub(crate) fn sync_note_editor_for_active_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = self.committed_address().to_owned();
        let pin_id = self
            .controller
            .active_tab()
            .and_then(|t| t.pin_id.or(t.global_pin_id));
        let ws = self.controller.workspace_chip_label();

        self.right_panel.note_pending_private_consent = false;
        self.right_panel.note_dirty = false;

        match resolve_active_note_key(self.right_panel.note_scope, &url, pin_id, &ws) {
            Ok(key) => {
                let path = self.notes_store.path_for(&key).ok();
                let doc = self
                    .notes_store
                    .read_note(&NoteAccessContext::local_owner(), &key)
                    .ok()
                    .flatten();
                let content = doc.as_ref().map(|d| d.content.clone()).unwrap_or_default();
                self.right_panel.note_last_mtime_ms = doc.and_then(|d| d.modified_ms);
                self.right_panel.note_current_key = Some(key);
                self.right_panel.note_current_path = path;
                self.right_panel.note_status_message = Some("Owner-only .md".into());

                self.note_syncing_programmatically = true;
                self.note_textarea
                    .update(cx, |area, cx| area.set_value(content, window, cx));
                self.note_syncing_programmatically = false;
                self.sync_note_preview_cache(cx);
            }
            Err(msg) => {
                self.right_panel.note_current_key = None;
                self.right_panel.note_current_path = None;
                self.right_panel.note_last_mtime_ms = None;
                self.right_panel.note_preview_cache = None;
                self.right_panel.note_status_message = Some(msg);
                self.note_syncing_programmatically = true;
                self.note_textarea
                    .update(cx, |area, cx| area.set_value(String::new(), window, cx));
                self.note_syncing_programmatically = false;
            }
        }
        cx.notify();
    }

    pub(crate) fn save_active_note(
        &mut self,
        explicit_private_consent: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = self.right_panel.note_current_key.clone() else {
            return;
        };
        let content = self.note_textarea.read(cx).value().to_string();
        let is_private = self.controller.active_tab().is_some_and(|t| t.is_private);

        match save_note_with_privacy_guard(
            &self.notes_store,
            &key,
            &content,
            is_private,
            explicit_private_consent,
        ) {
            Ok(doc) => {
                self.right_panel.note_dirty = false;
                self.right_panel.note_pending_private_consent = false;
                self.right_panel.note_current_path = Some(doc.path.clone());
                self.right_panel.note_last_mtime_ms = doc.modified_ms;
                self.right_panel.note_status_message = Some("Saved".into());

                // Mirror non-private note metadata + body into SQLite FTS5 (`notes_meta` / `notes_fts`).
                if !is_private {
                    self.index_note_in_store(&doc);
                }
            }
            Err(NotesError::PrivateWriteRequiresConsent) => {
                self.right_panel.note_pending_private_consent = true;
                self.right_panel.note_status_message =
                    Some("Private window · confirm disk write".into());
            }
            Err(err) => {
                self.right_panel.note_status_message = Some(format!("Save error: {err}"));
            }
        }
        cx.notify();
    }

    fn index_note_in_store(&mut self, doc: &omasium_notes::NoteDocument) {
        let now_ms = self.now_wall_ms();
        let path_str = doc.path.display().to_string();
        let workspace_id_for_ws = self
            .controller
            .state()
            .window(self.controller.window_id())
            .and_then(|w| w.workspace_id);
        let generated_id = self.ulids.generate(now_ms);
        let Some(store) = self.controller.store_mut() else {
            return;
        };
        let existing_id = store
            .list_notes_meta()
            .ok()
            .and_then(|list| list.into_iter().find(|n| n.file_path == path_str))
            .map(|n| n.id);
        let id = existing_id.unwrap_or(generated_id);

        let (scope_kind, canonical_url, pin_id, workspace_id) = match &doc.key {
            omasium_notes::NoteKey::PageUrl { canonical_url } => {
                (NoteScopeKind::Page, Some(canonical_url.clone()), None, None)
            }
            omasium_notes::NoteKey::Pin { pin_id } => {
                (NoteScopeKind::Page, None, Some(*pin_id), None)
            }
            omasium_notes::NoteKey::Workspace { .. } => {
                (NoteScopeKind::Workspace, None, None, workspace_id_for_ws)
            }
        };
        let title = doc
            .content
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.trim().trim_start_matches('#').trim().to_owned())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| doc.key.file_name());
        let rec = NoteMetaRecord {
            id,
            scope_kind,
            canonical_url,
            pin_id,
            workspace_id,
            file_path: path_str,
            title,
            content_sha256: doc.content_sha256.clone(),
            updated_at_ms: now_ms as i64,
            hlc_ts: store.next_hlc(now_ms),
            deleted_at: None,
        };
        let _ = store.upsert_note_meta(&rec, &doc.content);
        self.invalidate_chrome_flags_cache();
    }

    pub(crate) fn reload_active_note_from_disk(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_note_editor_for_active_tab(window, cx);
        self.invalidate_chrome_flags_cache();
        self.right_panel.note_status_message = Some("Reloaded from disk".into());
        cx.notify();
    }

    fn reload_active_note_if_changed_on_disk(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ref key) = self.right_panel.note_current_key else {
            return;
        };
        if let Ok(Some(doc)) = self
            .notes_store
            .read_note(&NoteAccessContext::local_owner(), key)
            && doc.modified_ms != self.right_panel.note_last_mtime_ms
        {
            self.right_panel.note_last_mtime_ms = doc.modified_ms;
            self.right_panel.note_dirty = false;
            self.note_syncing_programmatically = true;
            self.note_textarea
                .update(cx, |area, cx| area.set_value(doc.content, window, cx));
            self.note_syncing_programmatically = false;
            self.sync_note_preview_cache(cx);
            self.right_panel.note_status_message = Some("Reloaded external edit".into());
            cx.notify();
        }
    }

    pub(crate) fn open_active_note_in_editor(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.right_panel.note_current_key.clone() else {
            return;
        };
        let Ok(path) = self.notes_store.path_for(&key) else {
            return;
        };
        if !path.exists() {
            let is_private = self.controller.active_tab().is_some_and(|t| t.is_private);
            if is_private {
                self.right_panel.note_pending_private_consent = true;
                cx.notify();
                return;
            }
            let content = self.note_textarea.read(cx).value().to_string();
            let _ = save_note_with_privacy_guard(&self.notes_store, &key, &content, false, false);
        }
        match open_note_in_external_editor(&path) {
            Ok(editor) => {
                self.right_panel.note_status_message = Some(format!("Opened in {editor}"));
            }
            Err(err) => {
                self.right_panel.note_status_message = Some(err);
            }
        }
        cx.notify();
    }

    pub(crate) fn dismiss_note_private_consent(&mut self, cx: &mut Context<Self>) {
        self.right_panel.note_pending_private_consent = false;
        self.right_panel.note_status_message = Some("Kept unsaved (Private)".into());
        cx.notify();
    }

    fn append_selection_to_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clip_text) = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .filter(|s| !s.trim().is_empty())
        else {
            self.show_toast("Copy text first to add selection to note", window, cx);
            return;
        };
        let url = self.committed_address().to_owned();
        let pin_id = self
            .controller
            .active_tab()
            .and_then(|t| t.pin_id.or(t.global_pin_id));
        let ws = self.controller.workspace_chip_label();
        let key = match resolve_active_note_key(NoteScope::Page, &url, pin_id, &ws) {
            Ok(k) => k,
            Err(_) => match resolve_active_note_key(NoteScope::Workspace, &url, pin_id, &ws) {
                Ok(k) => k,
                Err(err) => {
                    self.show_toast(err, window, cx);
                    return;
                }
            },
        };
        let is_private = self.controller.active_tab().is_some_and(|t| t.is_private);
        let ctx = if is_private {
            NoteAccessContext::local_owner_private(false)
        } else {
            NoteAccessContext::local_owner()
        };
        let res = if url.starts_with("http://") || url.starts_with("https://") {
            self.notes_store
                .append_selection(&ctx, &key, &clip_text, &url)
        } else {
            self.notes_store
                .append_text(&ctx, &key, &format!("> {clip_text}\n"))
        };
        match res {
            Ok(doc) => {
                if !is_private {
                    self.index_note_in_store(&doc);
                }
                if self.right_panel.open && self.right_panel.active_tab == PanelTab::Note {
                    self.sync_note_editor_for_active_tab(window, cx);
                }
                // Never auto-opens the right panel; lights up `•` on `◨` cleanly!
                self.show_toast("Added quote to note (•)", window, cx);
            }
            Err(NotesError::PrivateWriteRequiresConsent) => {
                self.right_panel.open_tab(PanelTab::Note);
                self.right_panel.note_pending_private_consent = true;
                self.show_toast(
                    "Private window · confirm note write in Note tab",
                    window,
                    cx,
                );
            }
            Err(err) => {
                self.show_toast(format!("Note append failed: {err}"), window, cx);
            }
        }
    }

    // -------------------------------------------------------------------------
    // Embedded Omarchy Default Agent Tab (`Ctrl+Alt+A`, lazy-spawned)
    // -------------------------------------------------------------------------

    fn build_agent_launch_context(&self, cx: &App) -> AgentLaunchContext {
        let tab = self.controller.active_tab();
        let tab_id = tab.map(|t| t.id.to_string()).unwrap_or_default();
        let is_private = tab.is_some_and(|t| t.is_private);
        let workspace = self.controller.workspace_chip_label();
        let linked_repo = self
            .controller
            .state()
            .window(self.controller.window_id())
            .and_then(|w| w.workspace_id)
            .and_then(|wid| self.controller.state().workspace(wid))
            .and_then(|ws| ws.project_link.as_ref())
            .and_then(|p| p.git_repo.as_deref())
            .or_else(|| {
                self.config_manager
                    .config()
                    .workspaces
                    .iter()
                    .find(|w| w.name == workspace)
                    .and_then(|w| w.project.as_ref())
                    .and_then(|p| p.repo.as_deref())
            });
        let project_dir = resolve_agent_project_dir(
            linked_repo,
            &self.config_manager.config().agent.fallback_dir,
        );
        let broker = cx.try_global::<AppBroker>().and_then(|b| b.server.as_ref());
        let socket_path = broker
            .map(|srv| srv.socket_path().to_path_buf())
            .unwrap_or_else(default_omasium_socket_path);
        // Strictly strip the broker owner session token when the active tab is Private!
        let session_token = (!is_private)
            .then(|| broker.map(|srv| srv.owner_token().as_str().to_owned()))
            .flatten();
        AgentLaunchContext {
            socket_path,
            session_token,
            tab_id,
            workspace,
            project_dir,
            is_private,
        }
    }

    fn ensure_agent_started_if_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.right_panel.open || self.right_panel.active_tab != PanelTab::Agent {
            return;
        }
        let ctx = self.build_agent_launch_context(cx);
        let agent_cfg = self.config_manager.config().agent.clone();
        self.agent_tab
            .ensure_started(&agent_cfg, ctx, 80, 28, window, cx);
    }

    pub(crate) fn restart_agent_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ctx = self.build_agent_launch_context(cx);
        let agent_cfg = self.config_manager.config().agent.clone();
        self.agent_tab
            .start_fresh(&agent_cfg, ctx, 80, 28, window, cx);
        self.agent_focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn choose_default_agent(&mut self, cx: &mut Context<Self>) {
        if AgentTabController::launch_choose_default_agent() {
            self.show_toast_bg("Opened Omarchy Agents selector", cx);
        } else {
            self.show_toast_bg("Could not launch omarchy-shell omarchy.agents open", cx);
        }
    }

    pub(crate) fn pop_out_agent_tab(&mut self, cx: &mut Context<Self>) {
        let agent_cfg = self.config_manager.config().agent.clone();
        if self.agent_tab.pop_out_session(&agent_cfg) {
            self.show_toast_bg("Popped agent session out to Hyprland terminal", cx);
        } else {
            self.show_toast_bg("Unable to pop out agent session", cx);
        }
    }

    pub(crate) fn focus_agent_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_region = FocusRegion::RightPanel;
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_address(cx));
        self.agent_focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn write_agent_input(&self, bytes: &[u8]) {
        self.agent_tab.write_bytes(bytes);
    }

    pub(crate) fn poll_agent_status(&mut self) {
        self.agent_tab.poll_exit();
    }

    // -------------------------------------------------------------------------
    // Palette (`Ctrl+K` / `Ctrl+T` / `Ctrl+Shift+P`), Archive (`Ctrl+H` / `Ctrl+J`),
    // Tab Overview (`Ctrl+Shift+A`) & Workspaces (`Ctrl+Shift+J` / `Alt 1–9`)
    // -------------------------------------------------------------------------

    pub(crate) fn open_command_palette(
        &mut self,
        new_tab_mode: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        if self.chrome.overlay == Some(OverlayKind::Palette)
            && self.chrome.palette_new_tab_mode == new_tab_mode
            && self.palette_input.read(cx).value().is_empty()
        {
            self.dismiss_overlay(None, window, cx);
            return;
        }
        self.address_editing = false;
        self.cancel_passkey_if_active();
        self.chrome.palette_new_tab_mode = new_tab_mode;
        self.chrome.open_overlay(OverlayKind::Palette);
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_overlay(cx));
        self.palette_input.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn open_palette_with_prefix(
        &mut self,
        prefix: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        if self.chrome.overlay == Some(OverlayKind::Palette)
            && !self.chrome.palette_new_tab_mode
            && self.palette_input.read(cx).value().as_ref() == prefix
        {
            self.dismiss_overlay(None, window, cx);
            return;
        }
        self.address_editing = false;
        self.cancel_passkey_if_active();
        self.chrome.palette_new_tab_mode = false;
        self.chrome.open_overlay(OverlayKind::Palette);
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_overlay(cx));
        let initial = prefix.to_owned();
        self.palette_input.update(cx, |input, cx| {
            input.set_value(initial, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn set_palette_query(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chrome.palette_selected = 0;
        self.palette_input.update(cx, |input, cx| {
            input.set_value(query, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn palette_items(&self, cx: &App) -> Vec<PaletteItem> {
        let query = self.palette_input.read(cx).value();
        let connected_agents: Vec<shell::palette::ConnectedAgentSession> = self
            .supervision
            .sessions()
            .into_iter()
            .map(|s| shell::palette::ConnectedAgentSession {
                id: s.session_id.clone(),
                label: format!("{} ({})", s.client_label, s.state.state_label()),
                origin: s.origin.clone(),
                tab_id: Some(s.tab_id),
            })
            .collect();
        let sources = PaletteSources::collect(
            &self.controller,
            self.controller.store(),
            &self.notes_store,
            self.config_manager.config(),
            detect_omarchy_default_agent(),
            connected_agents,
        );
        build_palette_results(&query, &sources)
    }

    pub(crate) fn step_palette_selection(&mut self, reverse: bool, cx: &mut Context<Self>) {
        let count = self.palette_items(cx).len();
        self.chrome.step_palette(reverse, count);
        cx.notify();
    }

    fn open_page_in_new_tab(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_passkey_if_active();
        self.chrome.overlay = None;
        self.address_editing = false;
        self.chrome.fullscreen_bar_revealed = false;
        self.suspend_page_interaction(window, cx);
        let opener = self.controller.active_tab_id();
        if let Ok((_, effects)) = self.controller.open_new_tab(page, opener, true) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.sync_note_editor_for_active_tab(window, cx);
        self.controller.save_session_snapshot();
        self.restore_address(window, cx);
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn execute_palette_action(
        &mut self,
        action: PaletteAction,
        button: Option<PointerButton>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let open_in_new_tab = self.chrome.palette_new_tab_mode;
        self.dismiss_overlay(button, window, cx);
        match action {
            PaletteAction::Navigate(page) => {
                if open_in_new_tab {
                    self.open_page_in_new_tab(page, window, cx);
                } else {
                    self.navigate_to(page, window, cx);
                }
            }
            PaletteAction::ActivateTab(tid) => self.activate_tab_by_id(tid, window, cx),
            PaletteAction::ActivatePin(pid) => self.activate_pin(pid, window, cx),
            PaletteAction::OpenReadingItem {
                id,
                url,
                title,
                file_path,
            } => {
                if open_in_new_tab {
                    self.open_page_in_new_tab(Page::Start, window, cx);
                }
                self.open_reading_list_item(id, url, title, file_path, window, cx);
            }
            PaletteAction::OpenNote {
                canonical_url,
                is_workspace,
                ..
            } => {
                if let Some(url) = canonical_url {
                    if open_in_new_tab {
                        self.open_page_in_new_tab(Page::from_stored_url(&url), window, cx);
                    } else {
                        self.navigate_to(Page::from_stored_url(&url), window, cx);
                    }
                }
                self.right_panel.note_scope = if is_workspace {
                    NoteScope::Workspace
                } else {
                    NoteScope::Page
                };
                self.open_right_panel_tab(PanelTab::Note, window, cx);
            }
            PaletteAction::OpenAgentTab => {
                self.open_right_panel_tab(PanelTab::Agent, window, cx);
            }
            PaletteAction::MoveActiveTabToWorkspace(workspace_index) => {
                if let Some(tab_id) = self.controller.active_tab_id() {
                    self.move_tab_to_workspace(tab_id, workspace_index, window, cx);
                }
            }
            PaletteAction::RunCommand(cmd_id) => {
                self.execute_palette_command(&cmd_id, window, cx);
            }
        }
    }

    fn execute_palette_command(
        &mut self,
        cmd_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match cmd_id {
            "page.copy_address" => self.copy_active_address(cx),
            "reader.toggle" => self.toggle_reader_mode(window, cx),
            "reader.view" => self.toggle_reader_view_mode(window, cx),
            "page.copy_markdown" => self.copy_active_markdown(cx),
            "note.open" | "panel.open:note" => {
                self.open_right_panel_tab(PanelTab::Note, window, cx);
            }
            "note.append_selection" => self.append_selection_to_note(window, cx),
            "panel.open:agent" => self.open_right_panel_tab(PanelTab::Agent, window, cx),
            "panel.open:read" | "reading_list.open" => {
                self.open_right_panel_tab(PanelTab::Read, window, cx);
            }
            "panel.open:saved" => self.open_right_panel_tab(PanelTab::Saved, window, cx),
            "panel.open:about" => self.open_right_panel_tab(PanelTab::About, window, cx),
            "panel.toggle" => self.toggle_right_panel(window, cx),
            "panel.maximize" | "panel.restore" => self.toggle_right_panel_maximize(window, cx),
            "reading_list.save" => self.save_active_to_reading_list(false, window, cx),
            "bookmark.add" => self.toggle_bookmark_active(cx),
            "archive.visited" => self.open_archive_at_scope(ArchiveScope::Visited, window, cx),
            "archive.downloads" => self.open_archive_at_scope(ArchiveScope::Downloads, window, cx),
            "overview.toggle" => self.open_overlay(OverlayKind::TabOverview, window, cx),
            "shortcuts.guide" => self.open_overlay(OverlayKind::ShortcutGuide, window, cx),
            "settings.open" => self.open_overlay(OverlayKind::Settings, window, cx),
            "workspace.switch" => self.open_overlay(OverlayKind::WorkspaceDropdown, window, cx),
            "workspace.new" => self.open_new_workspace_prompt(window, cx),
            "workspace.change_icon" => self.open_workspace_icon_picker_for_active(window, cx),
            "folder.new_tab" => self.begin_rail_folder_prompt(
                RailFolderPrompt::Create {
                    parent: None,
                    pinned: false,
                    attach_tab: None,
                },
                "",
                window,
                cx,
            ),
            "folder.new_pinned" => self.begin_rail_folder_prompt(
                RailFolderPrompt::Create {
                    parent: None,
                    pinned: true,
                    attach_tab: None,
                },
                "",
                window,
                cx,
            ),
            "folder.group_active_tab" => {
                if let Some(tid) = self.controller.active_tab_id() {
                    self.begin_rail_folder_prompt(
                        RailFolderPrompt::Create {
                            parent: None,
                            pinned: false,
                            attach_tab: Some(tid),
                        },
                        "",
                        window,
                        cx,
                    );
                }
            }
            "workspace.private" => self.open_private_workspace(None, window, cx),
            "workspace.end_private" => self.end_private_workspace(window, cx),
            "split.close" => self.unsplit_active_view(window, cx),
            "split.swap" => self.swap_split_panes(cx),
            "split.flip" => self.flip_split_axis(cx),
            "devtools.toggle" => self.toggle_devtools(window, cx),
            "devtools.picker" => self.toggle_inspect_picker(window, cx),
            "page.find" => self.open_find_in_page(window, cx),
            "page.view_source" => self.open_active_view_source(window, cx),
            "page.print_pdf" => self.print_active_page_to_pdf(window, cx),
            "window.new" | "window.open" => self.open_new_browser_window(None, cx),
            "tab.detach" => {
                if let Some(tid) = self.controller.active_tab_id() {
                    self.detach_tab_to_new_window(tid, window, cx);
                }
            }
            "peek.open" => self.open_peek_window(None, cx),
            "pip.toggle" => self.open_pip_window(None, cx),
            "route.always_here" => self.toggle_site_routing_rule_for_active(window, cx),
            "rail.toggle" => self.toggle_rail(window, cx),
            "pin.toggle" | "pin.add" => self.toggle_pin_active(cx),
            "tab.open" => self.open_new_tab(window, cx),
            "tab.close" => self.close_active_tab(window, cx),
            "tab.reload" => self.reload_active_tab(window, cx),
            "tab.back" => self.navigate_back(window, cx),
            "tab.forward" => self.navigate_forward(window, cx),
            "media.mute" => self.toggle_active_tab_mute(cx),
            "vault.autofill" => self.open_vault_picker(window, cx),
            "supervision.lend_tab" => self.open_lend_tab_modal_for_active(None, window, cx),
            "supervision.request_grant" => {
                let _ = self.open_pairing_consent_modal(
                    "External CLI / MCP Client".to_owned(),
                    "page.snapshot".to_owned(),
                    "Inspect page accessibility snapshot and visible text on this origin."
                        .to_owned(),
                    window,
                    cx,
                );
            }
            "supervision.private_handoff" => {
                if let Some(tid) = self.controller.active_tab_id() {
                    let url = self.committed_address().to_owned();
                    let host = host_from_url(&url);
                    let origin = if host.is_empty() { url } else { host };
                    let _ = self.enter_private_handoff_modal(
                        tid,
                        origin,
                        omasium_omarchy::WaitingReason::TwoFactor,
                        window,
                        cx,
                    );
                }
            }
            "supervision.disconnect_all" => self.disconnect_all_agent_sessions(window, cx),
            "memory.freeze_idle" => self.freeze_idle_tabs_now(window, cx),
            "memory.preset.light" => {
                self.set_memory_preset(omasium_ram::MemoryPreset::Light, cx);
                self.show_toast("RAM preset: Light", window, cx);
            }
            "memory.preset.balanced" => {
                self.set_memory_preset(omasium_ram::MemoryPreset::Balanced, cx);
                self.show_toast("RAM preset: Balanced", window, cx);
            }
            "memory.preset.performance" => {
                self.set_memory_preset(omasium_ram::MemoryPreset::Performance, cx);
                self.show_toast("RAM preset: Performance", window, cx);
            }
            "extensions.manage" => {
                self.open_right_panel_tab(PanelTab::About, window, cx);
            }
            "shield.zap" => {
                self.open_right_panel_tab(PanelTab::About, window, cx);
                self.zap_selector_input
                    .update(cx, |input, cx| input.focus(window, cx));
            }
            "bookmarks.import_html" | "bookmark.import" => {
                self.import_bookmarks_html_default(window, cx);
            }
            "bookmarks.export_html" | "bookmark.export" => {
                self.export_bookmarks_html_default(window, cx);
            }
            "config.reload" => self.reload_lua_config(window, cx),
            "passkey.preview" => {
                self.open_passkey_preview(PasskeyPreviewStage::ChoosingTransport, window, cx);
            }
            other => {
                self.show_toast(
                    format!("Action `{other}` ready via CLI catalog"),
                    window,
                    cx,
                );
            }
        }
    }

    fn apply_live_config_effects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cfg = self.config_manager.config().clone();
        self.right_panel.apply_config(&cfg.panel);
        self.notes_store = NotesStore::from_config(&cfg.notes);
        self.controller.set_reading_list_config(&cfg.reading_list);
        self.controller.apply_memory_config(&cfg.memory);
        self.controller.sync_configured_workspaces(&cfg.workspaces);
        let sync_data_dir = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local/share"))
            })
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("omasium");
        self.sync_manager
            .reload_config(cfg.sync.clone(), &sync_data_dir);
        self.mpris.update_config(cfg.media.clone());
        self.send_host_command(HostCommand::ConfigureDownloads {
            download_dir: expand_tilde(&cfg.downloads.dir).display().to_string(),
            write_origin_xattr: cfg.downloads.write_origin_xattr,
        });
        self.send_host_command(HostCommand::SetDefaultShieldMode {
            mode: store_to_wire_shield_mode(config_shield_to_store(cfg.shield.mode)),
        });
        self.vault_summary_cache = (
            cfg.vault.backend,
            vault_placeholder_summary(cfg.vault.backend),
        );
        self.vault_probe_inflight = false;
        self.refresh_vault_summary_async(cx);
        for reader in self.reader_tabs.values_mut() {
            reader.font_size = (cfg.reader.font_size as f32).clamp(12.0, 32.0);
        }
        self.sync_note_editor_for_active_tab(window, cx);
        self.invalidate_chrome_flags_cache();
        cx.notify();
    }

    pub(crate) fn reload_lua_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let outcome = self.config_manager.reload();
        if outcome.applied {
            self.apply_live_config_effects(window, cx);
            self.show_toast("Reloaded Lua configuration", window, cx);
        } else {
            let count = outcome.diagnostics.len();
            self.show_toast(
                format!("Config reload rejected ({count} errors); kept last good settings"),
                window,
                cx,
            );
        }
    }

    pub(crate) fn settings_snapshot(&self) -> SettingsSnapshot {
        let active = self.config_manager.active();
        let mem = self.controller.memory_status();
        let preset_label = match mem.policy_preset {
            omasium_ram::MemoryPreset::Light => "Light",
            omasium_ram::MemoryPreset::Balanced => "Balanced",
            omasium_ram::MemoryPreset::Performance => "Performance",
            omasium_ram::MemoryPreset::Custom => "Custom",
        };
        let ram_pressure_summary = format!(
            "{:?} pressure · {} MiB budget · {} max renderers",
            mem.pressure_level, mem.budget_mb, mem.max_active_renderers
        );
        let sync_snap = self.sync_manager.snapshot();
        let sync_summary = format!(
            "Mode: {} · {} synced entities · {}",
            sync_snap.mode_label,
            sync_snap.live_entities,
            sync_snap
                .last_summary
                .as_deref()
                .unwrap_or(&sync_snap.folder_path)
        );
        SettingsSnapshot {
            config: active.config.clone(),
            provenance: active.provenance.clone(),
            ui_overrides: self.config_manager.ui_overrides().clone(),
            config_lua_path: self.config_manager.config_path().display().to_string(),
            config_lua_loaded: active.loaded_from.is_some(),
            ui_prefs_path: self.config_manager.ui_prefs_path().display().to_string(),
            workspace_switcher_placement: self.chrome.workspace_switcher_placement,
            ram_preset_label: preset_label.to_owned(),
            ram_pressure_summary,
            sync_summary,
        }
    }

    pub(crate) fn select_settings_section(
        &mut self,
        section: SettingsSection,
        cx: &mut Context<Self>,
    ) {
        self.chrome.settings_section = section;
        self.chrome
            .settings_scroll
            .set_offset(gpui::point(px(0.), px(0.)));
        cx.notify();
    }

    fn apply_settings_ui_override(
        &mut self,
        field: &str,
        value: serde_json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.config_manager.set_ui_override(field, value) {
            Ok(omasium_config::UiOverrideStatus::Applied) => {
                if let Err(err) = self.config_manager.save_ui_overrides() {
                    self.show_toast(format!("Failed saving UI prefs: {err}"), window, cx);
                    return;
                }
                self.apply_live_config_effects(window, cx);
                self.show_toast(format!("Saved {field}"), window, cx);
            }
            Ok(omasium_config::UiOverrideStatus::ShadowedByLua { line, .. }) => {
                let line_note = line.map_or_else(String::new, |l| format!(" (line {l})"));
                self.show_toast(
                    format!("{field} is managed by config.lua{line_note} — edit in Lua Config"),
                    window,
                    cx,
                );
            }
            Err(err) => {
                self.show_toast(format!("Invalid setting {field}: {err}"), window, cx);
            }
        }
    }

    pub(crate) fn set_settings_bool(
        &mut self,
        field: &str,
        value: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_settings_ui_override(field, serde_json::Value::Bool(value), window, cx);
    }

    pub(crate) fn set_settings_str(
        &mut self,
        field: &str,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_settings_ui_override(
            field,
            serde_json::Value::String(value.to_owned()),
            window,
            cx,
        );
    }

    pub(crate) fn set_settings_u64(
        &mut self,
        field: &str,
        value: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_settings_ui_override(field, serde_json::Value::from(value), window, cx);
    }

    pub(crate) fn clear_settings_ui_override(
        &mut self,
        field: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.config_manager.clear_ui_override(field) {
            Ok(true) => {
                self.apply_live_config_effects(window, cx);
                self.show_toast(format!("Reset {field} to default"), window, cx);
            }
            Ok(false) => {}
            Err(err) => self.show_toast(format!("Reset failed: {err}"), window, cx),
        }
    }

    pub(crate) fn reset_all_settings_ui_overrides(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.config_manager.clear_all_ui_overrides() {
            Ok(n) => {
                self.apply_live_config_effects(window, cx);
                self.show_toast(format!("Reset {n} UI override(s)"), window, cx);
            }
            Err(err) => self.show_toast(format!("Reset failed: {err}"), window, cx),
        }
    }

    pub(crate) fn open_config_lua_in_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.config_manager.ensure_starter_config_lua() {
            Ok(path) => match open_note_in_external_editor(&path) {
                Ok(editor) => {
                    self.show_toast(format!("Opened config.lua in {editor}"), window, cx);
                }
                Err(err) => {
                    self.show_toast(format!("Could not open config.lua: {err}"), window, cx);
                }
            },
            Err(err) => self.show_toast(format!("Could not prepare config.lua: {err}"), window, cx),
        }
    }

    pub(crate) fn set_workspace_switcher_placement(
        &mut self,
        placement: WorkspaceSwitcherPlacement,
        cx: &mut Context<Self>,
    ) {
        self.chrome.workspace_switcher_placement = placement;
        cx.notify();
    }

    pub(crate) fn open_archive_at_scope(
        &mut self,
        scope: ArchiveScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        if self.chrome.overlay == Some(OverlayKind::Archive) && self.chrome.archive_scope == scope {
            self.dismiss_overlay(None, window, cx);
            return;
        }
        self.address_editing = false;
        self.cancel_passkey_if_active();
        self.chrome.archive_scope = scope;
        self.chrome.archive_delete_confirm_id = None;
        self.chrome.archive_last_scrolled.set(None);
        self.chrome.open_overlay(OverlayKind::Archive);
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_overlay(cx));
        self.archive_filter.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn archive_entries(&self, cx: &App) -> Vec<ArchiveEntry> {
        let query = self.archive_filter.read(cx).value();
        let fallback_visits = self.controller.recent_visits(60);
        let fallback_downloads = self.controller.downloads();
        let live_downloads: Vec<_> = self
            .controller
            .live_downloads()
            .into_iter()
            .cloned()
            .collect();
        query_archive_entries(
            self.chrome.archive_scope,
            &query,
            self.controller.store(),
            &self.notes_store,
            &fallback_visits,
            &fallback_downloads,
            &live_downloads,
        )
    }

    pub(crate) fn step_archive_selection(&mut self, reverse: bool, cx: &mut Context<Self>) {
        let count = self.archive_entries(cx).len();
        self.chrome.step_archive(reverse, count);
        cx.notify();
    }

    pub(crate) fn open_archive_entry(
        &mut self,
        entry: ArchiveEntry,
        button: Option<PointerButton>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_overlay(button, window, cx);
        match entry.action {
            ArchiveAction::NavigateUrl(url) => {
                self.navigate_to(Page::from_stored_url(&url), window, cx);
            }
            ArchiveAction::OpenReadingItem {
                id,
                url,
                title,
                file_path,
            } => {
                self.open_reading_list_item(id, url, title, file_path, window, cx);
            }
            ArchiveAction::OpenNote {
                canonical_url,
                is_workspace,
                ..
            } => {
                if let Some(url) = canonical_url {
                    self.navigate_to(Page::from_stored_url(&url), window, cx);
                }
                self.right_panel.note_scope = if is_workspace {
                    NoteScope::Workspace
                } else {
                    NoteScope::Page
                };
                self.open_right_panel_tab(PanelTab::Note, window, cx);
            }
            ArchiveAction::None => {}
        }
    }

    pub(crate) fn step_archive_scope(&mut self, reverse: bool, cx: &mut Context<Self>) {
        let next = self.chrome.archive_scope.step(reverse);
        self.set_archive_scope(next, cx);
    }

    pub(crate) fn handle_archive_forget_click(
        &mut self,
        entry: ArchiveEntry,
        cx: &mut Context<Self>,
    ) {
        if entry.scope == ArchiveScope::Notes {
            let key = entry.confirm_key();
            if self.chrome.archive_delete_confirm_id.as_deref() != Some(key.as_str()) {
                self.chrome.archive_delete_confirm_id = Some(key);
                cx.notify();
                return;
            }
            self.chrome.archive_delete_confirm_id = None;
        }
        self.forget_archive_item(entry, cx);
    }

    pub(crate) fn forget_selected_archive_entry(&mut self, cx: &mut Context<Self>) {
        let entries = self.archive_entries(cx);
        if let Some(entry) = entries.get(self.chrome.archive_selected).cloned() {
            self.handle_archive_forget_click(entry, cx);
        }
    }

    // -------------------------------------------------------------------------
    // Full-Viewport Tab Overview (`Ctrl+Shift+A`) & Workspaces (`Alt 1–9`)
    // -------------------------------------------------------------------------

    pub(crate) fn set_overview_filter(&mut self, filter: OverviewFilter, cx: &mut Context<Self>) {
        self.chrome.overview_filter = filter;
        self.chrome.overview_selected = 0;
        cx.notify();
    }

    pub(crate) fn step_overview_selection(&mut self, key: &str, cx: &mut Context<Self>) {
        let query = self.overview_filter_input.read(cx).value().to_string();
        let sections =
            collect_overview_sections(self, &self.controller, &query, self.chrome.overview_filter);
        let total = sections.total_len();
        let cols = self.chrome.overview_cols.get();
        self.chrome.overview_selected =
            step_overview_index(self.chrome.overview_selected, total, cols, key);
        cx.notify();
    }

    pub(crate) fn activate_overview_target(
        &mut self,
        target: OverviewTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chrome.overlay = None;
        match target {
            OverviewTarget::Tab(tid) => self.activate_tab_by_id(tid, window, cx),
            OverviewTarget::Pin(pid) => self.activate_pin(pid, window, cx),
        }
    }

    pub(crate) fn activate_selected_overview_card(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let query = self.overview_filter_input.read(cx).value().to_string();
        let sections =
            collect_overview_sections(self, &self.controller, &query, self.chrome.overview_filter);
        if let Some(card) = sections.get_flat(self.chrome.overview_selected) {
            let target = card.target;
            self.activate_overview_target(target, window, cx);
        }
    }

    pub(crate) fn close_selected_overview_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let query = self.overview_filter_input.read(cx).value().to_string();
        let sections =
            collect_overview_sections(self, &self.controller, &query, self.chrome.overview_filter);
        if let Some(card) = sections.get_flat(self.chrome.overview_selected)
            && let OverviewTarget::Tab(tid) = card.target
        {
            self.close_tab_by_id(tid, window, cx);
        }
    }

    pub(crate) fn switch_workspace(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        if self.find_bar.open {
            self.close_find_in_page(window, cx);
            return;
        }
        if let Some(dt) = &mut self.devtools_drawer
            && dt.inspect_picker_active
        {
            let target_vid = dt.target_view_id;
            dt.inspect_picker_active = false;
            if let Some(host) = &self.host {
                host.send_command(&shell::host_protocol::HostCommand::SetInspectPicker {
                    target_view_id: target_vid.raw(),
                    active: false,
                });
            }
            cx.notify();
            return;
        }
        if self.chrome.overlay == Some(OverlayKind::WorkspaceDropdown) {
            self.chrome.overlay = None;
        }
        self.chrome.workspace_dropdown_hovered = None;
        self.suspend_page_interaction(window, cx);
        let prev_label = self.controller.workspace_chip_label();
        let effects = self.controller.switch_to_workspace_index(index);
        let next_label = self.controller.workspace_chip_label();
        if !effects.is_empty() || next_label != prev_label {
            self.apply_engine_effects(effects, window, cx);
            self.sync_active_native_page(window, cx);
            self.sync_note_editor_for_active_tab(window, cx);
            self.restore_address(window, cx);
            self.controller.save_session_snapshot();
            self.focus_page(window, cx);
            self.show_toast(format!("Switched to {next_label}"), window, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn set_workspace_dropdown_hovered(
        &mut self,
        hovered: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        if self.chrome.workspace_dropdown_hovered != hovered {
            self.chrome.workspace_dropdown_hovered = hovered;
            cx.notify();
        }
    }

    pub(crate) fn begin_new_workspace_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chrome.creating_workspace = true;
        self.chrome.editing_workspace_icon_idx = None;
        self.chrome.new_workspace_icon = Some("layers".into());
        self.chrome.new_workspace_error = None;
        self.new_workspace_input.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn select_new_workspace_icon(&mut self, slug: String, cx: &mut Context<Self>) {
        self.chrome.new_workspace_icon = Some(slug);
        cx.notify();
    }

    pub(crate) fn toggle_workspace_icon_picker(&mut self, idx: usize, cx: &mut Context<Self>) {
        if self.chrome.editing_workspace_icon_idx == Some(idx) {
            self.chrome.editing_workspace_icon_idx = None;
        } else {
            self.chrome.editing_workspace_icon_idx = Some(idx);
            self.chrome.creating_workspace = false;
        }
        cx.notify();
    }

    pub(crate) fn set_workspace_icon(
        &mut self,
        idx: usize,
        icon: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self
            .controller
            .set_workspace_icon_by_index(idx, icon)
            .is_ok()
        {
            self.chrome.editing_workspace_icon_idx = None;
            self.show_toast_bg("Updated workspace icon", cx);
            cx.notify();
        }
    }

    pub(crate) fn open_workspace_icon_picker_for_active(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controller.is_private_workspace_active() {
            return;
        }
        let active_idx = self
            .controller
            .workspace_items()
            .iter()
            .find(|w| w.is_active)
            .map_or(0, |w| w.index);
        if self.chrome.overlay != Some(OverlayKind::WorkspaceDropdown) {
            self.open_overlay(OverlayKind::WorkspaceDropdown, window, cx);
        }
        self.chrome.creating_workspace = false;
        self.chrome.editing_workspace_icon_idx = Some(active_idx);
        cx.notify();
    }

    pub(crate) fn cancel_new_workspace_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chrome.creating_workspace = false;
        self.chrome.new_workspace_icon = None;
        self.chrome.new_workspace_error = None;
        self.new_workspace_input
            .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn open_new_workspace_prompt(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chrome.overlay != Some(OverlayKind::WorkspaceDropdown) {
            self.open_overlay(OverlayKind::WorkspaceDropdown, window, cx);
        }
        self.begin_new_workspace_input(window, cx);
    }

    pub(crate) fn submit_new_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.new_workspace_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.chrome.new_workspace_error = Some("Enter a workspace name".into());
            cx.notify();
            return;
        }
        let chosen_icon = self.chrome.new_workspace_icon.clone();
        match self
            .controller
            .create_and_activate_workspace_with_icon(&name, chosen_icon)
        {
            Ok((_, created_name, effects)) => {
                self.chrome.creating_workspace = false;
                self.chrome.new_workspace_icon = None;
                self.chrome.new_workspace_error = None;
                self.chrome.overlay = None;
                self.chrome.workspace_dropdown_hovered = None;
                self.new_workspace_input
                    .update(cx, |input, cx| input.set_value(String::new(), window, cx));
                self.suspend_page_interaction(window, cx);
                self.apply_engine_effects(effects, window, cx);
                self.sync_active_native_page(window, cx);
                self.sync_note_editor_for_active_tab(window, cx);
                self.restore_address(window, cx);
                self.focus_page(window, cx);
                self.show_toast(format!("Created workspace \"{created_name}\""), window, cx);
            }
            Err(err) => {
                self.chrome.new_workspace_error = Some(err.to_string());
                cx.notify();
            }
        }
    }

    // -------------------------------------------------------------------------
    // Rail Tab & Pinned Folders (`omasium-core::Folder`)
    // -------------------------------------------------------------------------

    pub(crate) fn begin_rail_folder_prompt(
        &mut self,
        prompt: RailFolderPrompt,
        initial_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controller.is_private_workspace_active() {
            self.show_toast(
                "Folders are not persisted in Private workspaces",
                window,
                cx,
            );
            return;
        }
        if self.controller.rail_folded() {
            let _ = self.controller.toggle_rail_folded();
        }
        self.chrome.rail_folder_prompt = Some(prompt);
        self.chrome.rail_folder_error = None;
        let initial = initial_text.to_owned();
        self.rail_folder_input.update(cx, |input, cx| {
            input.set_value(initial, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn cancel_rail_folder_prompt(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chrome.rail_folder_prompt = None;
        self.chrome.rail_folder_error = None;
        self.rail_folder_input
            .update(cx, |input, cx| input.set_value(String::new(), window, cx));
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn submit_rail_folder_prompt(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self.chrome.rail_folder_prompt.clone() else {
            return;
        };
        let title = self.rail_folder_input.read(cx).value().trim().to_owned();
        if title.is_empty() {
            self.chrome.rail_folder_error = Some("Enter a folder name".into());
            cx.notify();
            return;
        }
        let result = match prompt {
            RailFolderPrompt::Create {
                parent,
                pinned,
                attach_tab: Some(tab_id),
            } => {
                if parent.is_none() {
                    self.controller
                        .create_folder_with_tab(&title, tab_id, pinned)
                        .map(|_| format!("Grouped tab in \"{title}\""))
                } else {
                    self.controller
                        .create_folder_in_active_scope(&title, parent, pinned)
                        .and_then(|fid| self.controller.move_tab_to_folder(tab_id, Some(fid)))
                        .map(|()| format!("Grouped tab in \"{title}\""))
                }
            }
            RailFolderPrompt::Create {
                parent,
                pinned,
                attach_tab: None,
            } => self
                .controller
                .create_folder_in_active_scope(&title, parent, pinned)
                .map(|_| {
                    if pinned {
                        format!("Created pinned folder \"{title}\"")
                    } else {
                        format!("Created folder \"{title}\"")
                    }
                }),
            RailFolderPrompt::Rename { folder_id } => self
                .controller
                .rename_folder(folder_id, &title)
                .map(|()| format!("Renamed folder to \"{title}\"")),
        };
        match result {
            Ok(msg) => {
                self.chrome.rail_folder_prompt = None;
                self.chrome.rail_folder_error = None;
                self.rail_folder_input
                    .update(cx, |input, cx| input.set_value(String::new(), window, cx));
                self.focus_page(window, cx);
                self.show_toast(msg, window, cx);
            }
            Err(err) => {
                self.chrome.rail_folder_error = Some(err.to_string());
                cx.notify();
            }
        }
    }

    pub(crate) fn set_folder_pinned(
        &mut self,
        folder_id: FolderId,
        pinned: bool,
        cx: &mut Context<Self>,
    ) {
        let title = self
            .controller
            .folder(folder_id)
            .map(|f| f.title.clone())
            .unwrap_or_else(|| "Folder".into());
        if self.controller.set_folder_pinned(folder_id, pinned).is_ok() {
            self.show_toast_bg(
                &if pinned {
                    format!("Pinned folder \"{title}\"")
                } else {
                    format!("Unpinned folder \"{title}\"")
                },
                cx,
            );
            cx.notify();
        }
    }

    pub(crate) fn open_folder_context_menu(
        &mut self,
        folder_id: FolderId,
        anchor_x: f32,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(folder) = self.controller.folder(folder_id) else {
            return;
        };
        let title = folder.title.clone();
        let is_pinned = folder.kind == FolderKind::Pinned;
        let collapsed = folder.collapsed;
        let depth = self.controller.state().folder_depth(folder_id).unwrap_or(1);
        let item_count = folder.pins.len() + folder.tabs.len();
        self.open_context_menu_with_target(
            anchor_x,
            anchor_y,
            ContextMenuTarget::FolderRow {
                folder_id,
                title,
                is_pinned,
                collapsed,
                depth,
                item_count,
            },
            window,
            cx,
        );
    }

    // -------------------------------------------------------------------------
    // Native Omarchy-Themed GPUI Context Menu (Web Pages + Browser Chrome)
    // -------------------------------------------------------------------------

    fn open_context_menu_with_target(
        &mut self,
        anchor_x: f32,
        anchor_y: f32,
        target: ContextMenuTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        self.address_editing = false;
        self.cancel_passkey_if_active();
        let menu = ContextMenuState::new(anchor_x, anchor_y, target);
        self.chrome.open_overlay(OverlayKind::ContextMenu);
        self.chrome.context_menu = Some(menu);
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_overlay(cx));
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn open_web_context_menu(
        &mut self,
        request: ContextMenuRequest,
        anchor_x: f32,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let nav = self.active_topbar_nav_state();
        let reader_active = self.is_active_tab_in_reader();
        self.open_context_menu_with_target(
            anchor_x,
            anchor_y,
            ContextMenuTarget::WebPage {
                request,
                can_go_back: nav.can_go_back,
                can_go_forward: nav.can_go_forward,
                is_loading: nav.is_loading,
                reader_active,
            },
            window,
            cx,
        );
    }

    pub(crate) fn open_tab_context_menu(
        &mut self,
        tab_id: TabId,
        anchor_x: f32,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.controller.tab(tab_id) else {
            return;
        };
        let view_id = tab.view_id;
        let url = tab.current_url.clone();
        let is_pinned = tab.is_pinned();
        let is_private = tab.is_private;
        let is_muted = view_id.is_some_and(|vid| self.controller.view_audio_state(vid).muted);
        let is_in_split = self
            .controller
            .active_split()
            .is_some_and(|s| s.primary == tab_id || s.secondary == tab_id);
        let has_other_tabs = self.controller.tab_count() > 1;
        let current_win_id = window.window_handle().window_id();
        let has_other_window = cx.try_global::<OpenBrowserWindows>().is_some_and(|reg| {
            reg.entries.iter().any(|(win_handle, shell_weak)| {
                win_handle.window_id() != current_win_id
                    && shell_weak.upgrade().is_some_and(|s| {
                        let read = s.read(cx);
                        read.window_mode == WindowMode::Browser
                            && read.controller.is_private_workspace_active() == is_private
                    })
            })
        });
        let other_unpinned_count = self.controller.other_unpinned_tab_count(tab_id);
        let current_folder_id = tab.folder_id;
        let available_folders = if is_private {
            Vec::new()
        } else {
            self.controller
                .folders_in_active_scope()
                .into_iter()
                .map(|f| (f.id, f.title, f.kind == FolderKind::Pinned))
                .collect()
        };
        let other_workspaces = if is_private {
            Vec::new()
        } else {
            self.controller
                .workspace_items()
                .into_iter()
                .filter(|w| !w.is_active)
                .map(|w| (w.index, w.name, w.icon))
                .collect()
        };
        self.open_context_menu_with_target(
            anchor_x,
            anchor_y,
            ContextMenuTarget::TabRow {
                tab_id,
                view_id,
                url,
                is_pinned,
                is_muted,
                is_in_split,
                is_private,
                has_other_tabs,
                has_other_window,
                other_unpinned_count,
                current_folder_id,
                available_folders,
                other_workspaces,
            },
            window,
            cx,
        );
    }

    pub(crate) fn open_pin_context_menu(
        &mut self,
        pin_id: PinId,
        anchor_x: f32,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pin) = self.controller.pin(pin_id) else {
            return;
        };
        let tab_id = pin.tab_id;
        let url = pin.current_url.clone();
        let view_id = tab_id
            .and_then(|tid| self.controller.tab(tid))
            .and_then(|t| t.view_id);
        let is_private = tab_id
            .and_then(|tid| self.controller.tab(tid))
            .is_some_and(|t| t.is_private);
        let is_muted = view_id.is_some_and(|vid| self.controller.view_audio_state(vid).muted);
        let is_in_split = tab_id.is_some_and(|tid| {
            self.controller
                .active_split()
                .is_some_and(|s| s.primary == tid || s.secondary == tid)
        });
        let has_other_tabs = self.controller.tab_count() > 1;
        let other_unpinned_count = tab_id
            .map(|tid| self.controller.other_unpinned_tab_count(tid))
            .unwrap_or(0);
        let current_folder_id = pin.folder_id;
        let pinned_folders = if is_private {
            Vec::new()
        } else {
            self.controller
                .folders_in_active_scope()
                .into_iter()
                .filter(|f| f.kind == FolderKind::Pinned)
                .map(|f| (f.id, f.title))
                .collect()
        };
        let other_workspaces = if is_private {
            Vec::new()
        } else {
            self.controller
                .workspace_items()
                .into_iter()
                .filter(|w| !w.is_active)
                .map(|w| (w.index, w.name, w.icon))
                .collect()
        };
        self.open_context_menu_with_target(
            anchor_x,
            anchor_y,
            ContextMenuTarget::PinnedTab {
                pin_id,
                tab_id,
                view_id,
                url,
                is_muted,
                is_in_split,
                is_private,
                has_other_tabs,
                other_unpinned_count,
                current_folder_id,
                pinned_folders,
                other_workspaces,
            },
            window,
            cx,
        );
    }

    pub(crate) fn open_tab_bar_context_menu(
        &mut self,
        anchor_x: f32,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let can_reopen_closed = self.controller.has_closed_tabs_to_reopen();
        let is_split = self.controller.active_split().is_some();
        let is_private = self.controller.is_private_workspace_active();
        self.open_context_menu_with_target(
            anchor_x,
            anchor_y,
            ContextMenuTarget::TabBar {
                can_reopen_closed,
                is_split,
                is_private,
            },
            window,
            cx,
        );
    }

    pub(crate) fn open_workspace_context_menu(
        &mut self,
        anchor_x: f32,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_private = self.controller.is_private_workspace_active();
        self.open_context_menu_with_target(
            anchor_x,
            anchor_y,
            ContextMenuTarget::WorkspacePill { is_private },
            window,
            cx,
        );
    }

    pub(crate) fn open_origin_context_menu(
        &mut self,
        anchor_x: f32,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = self.committed_address().to_owned();
        let reader_active = self.is_active_tab_in_reader();
        let has_clipboard_text = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .is_some_and(|t| !t.trim().is_empty());
        self.open_context_menu_with_target(
            anchor_x,
            anchor_y,
            ContextMenuTarget::OriginPill {
                url,
                reader_active,
                has_clipboard_text,
            },
            window,
            cx,
        );
    }

    pub(crate) fn set_context_menu_hovered(&mut self, idx: Option<usize>, cx: &mut Context<Self>) {
        if let Some(ref mut menu) = self.chrome.context_menu
            && menu.selected != idx
        {
            menu.set_hovered(idx);
            cx.notify();
        }
    }

    pub(crate) fn step_context_menu(&mut self, reverse: bool, cx: &mut Context<Self>) {
        if let Some(ref mut menu) = self.chrome.context_menu {
            menu.step_selection(reverse);
            cx.notify();
        }
    }

    pub(crate) fn activate_context_menu_index(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let action = self
            .chrome
            .context_menu
            .as_mut()
            .and_then(|menu| menu.activate_index(idx));
        if let Some(action) = action {
            self.execute_context_menu_action(action, window, cx);
        } else {
            // Destructive action was armed for 2nd-click confirmation — keep menu open & repaint.
            cx.notify();
        }
    }

    pub(crate) fn activate_selected_context_menu_item(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.chrome.context_menu.as_ref().and_then(|m| m.selected) else {
            return;
        };
        self.activate_context_menu_index(idx, window, cx);
    }

    pub(crate) fn execute_context_menu_action(
        &mut self,
        action: ContextMenuAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_overlay(None, window, cx);
        match action {
            ContextMenuAction::OpenUrlNewTab(url) => {
                self.open_page_in_new_tab(Page::from_stored_url(&url), window, cx);
            }
            ContextMenuAction::OpenUrlSplitView(url) => {
                if let Ok((_, effects)) = self.controller.open_url_in_split_view(&url) {
                    self.apply_engine_effects(effects, window, cx);
                    self.sync_active_native_page(window, cx);
                    self.sync_note_editor_for_active_tab(window, cx);
                    self.controller.save_session_snapshot();
                    self.focus_page(window, cx);
                    cx.notify();
                }
            }
            ContextMenuAction::OpenUrlPrivate(url) => {
                self.open_private_workspace(Some(Page::from_stored_url(&url)), window, cx);
            }
            ContextMenuAction::CopyText { text, toast } => {
                self.copy_text_with_toast(text, toast, window, cx);
            }
            ContextMenuAction::SearchWeb(query) => {
                if let Some(page) = Page::resolve(&query) {
                    self.open_page_in_new_tab(page, window, cx);
                }
            }
            ContextMenuAction::CefEdit {
                view_id,
                action,
                fallback_copy_text,
            } => {
                if matches!(
                    action,
                    ContextMenuEditAction::Copy | ContextMenuEditAction::Cut
                ) && let Some(text) = fallback_copy_text
                    && !text.is_empty()
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                if let Some(host) = &self.host {
                    host.context_menu_action(ViewId::new(view_id), action);
                }
            }
            ContextMenuAction::Back => self.navigate_back(window, cx),
            ContextMenuAction::Forward => self.navigate_forward(window, cx),
            ContextMenuAction::Reload => self.reload_active_tab(window, cx),
            ContextMenuAction::StopLoad => self.stop_active_tab(window, cx),
            ContextMenuAction::ToggleReaderMode => self.toggle_reader_mode(window, cx),
            ContextMenuAction::SaveToReadingList => {
                self.save_active_to_reading_list(false, window, cx);
            }
            ContextMenuAction::OpenPageDetails => {
                self.open_right_panel_tab(PanelTab::About, window, cx);
            }
            ContextMenuAction::InspectElement { view_id, x, y } => {
                self.inspect_element_at(ViewId::new(view_id), x, y, window, cx);
            }
            ContextMenuAction::FindInPage => {
                self.open_find_in_page(window, cx);
            }
            ContextMenuAction::ViewPageSource(url) => {
                self.open_view_source_url(&url, window, cx);
            }
            ContextMenuAction::PrintPagePdf => {
                self.print_active_page_to_pdf(window, cx);
            }
            ContextMenuAction::TogglePinTab(tab_id) => {
                let _ = self.controller.toggle_pin_tab(tab_id);
                self.controller.save_session_snapshot();
                cx.notify();
            }
            ContextMenuAction::UnpinById(pin_id) => {
                let _ = self.controller.unpin_by_id(pin_id);
                self.controller.save_session_snapshot();
                cx.notify();
            }
            ContextMenuAction::OpenTabInSplitView(tab_id) => {
                if let Ok(effects) = self.controller.open_tab_in_split_view(tab_id) {
                    self.apply_engine_effects(effects, window, cx);
                    self.sync_active_native_page(window, cx);
                    self.sync_note_editor_for_active_tab(window, cx);
                    self.controller.save_session_snapshot();
                    self.focus_page(window, cx);
                    cx.notify();
                }
            }
            ContextMenuAction::CloseSplitView => {
                self.unsplit_active_view(window, cx);
            }
            ContextMenuAction::DuplicateTab(tab_id) => {
                if let Ok((_, effects)) = self.controller.duplicate_tab(tab_id) {
                    self.apply_engine_effects(effects, window, cx);
                    self.sync_active_native_page(window, cx);
                    self.sync_note_editor_for_active_tab(window, cx);
                    self.controller.save_session_snapshot();
                    self.focus_page(window, cx);
                    cx.notify();
                }
            }
            ContextMenuAction::DetachTabToWindow(tab_id) => {
                self.detach_tab_to_new_window(tab_id, window, cx);
            }
            ContextMenuAction::MoveTabToOtherWindow(tab_id) => {
                self.move_tab_to_other_window(tab_id, window, cx);
            }
            ContextMenuAction::OpenInPeek(url) => {
                self.open_peek_window(Some(url), cx);
            }
            ContextMenuAction::MoveTabToWorkspace {
                tab_id,
                workspace_index,
            } => {
                self.move_tab_to_workspace(tab_id, workspace_index, window, cx);
            }
            ContextMenuAction::CreateTabFolder {
                pinned,
                parent,
                attach_tab,
            } => {
                self.begin_rail_folder_prompt(
                    RailFolderPrompt::Create {
                        parent,
                        pinned,
                        attach_tab,
                    },
                    "",
                    window,
                    cx,
                );
            }
            ContextMenuAction::MoveTabToFolder { tab_id, folder_id } => {
                let target_title = folder_id
                    .and_then(|fid| self.controller.folder(fid))
                    .map(|f| f.title.clone());
                if self
                    .controller
                    .move_tab_to_folder(tab_id, folder_id)
                    .is_ok()
                {
                    let msg = match target_title {
                        Some(title) => format!("Moved tab to \"{title}\""),
                        None => "Removed tab from folder".into(),
                    };
                    self.show_toast(msg, window, cx);
                }
            }
            ContextMenuAction::MovePinToFolder { pin_id, folder_id } => {
                let target_title = folder_id
                    .and_then(|fid| self.controller.folder(fid))
                    .map(|f| f.title.clone());
                if self
                    .controller
                    .move_pin_to_folder(pin_id, folder_id)
                    .is_ok()
                {
                    let msg = match target_title {
                        Some(title) => format!("Moved pin to \"{title}\""),
                        None => "Moved pin out of folder".into(),
                    };
                    self.show_toast(msg, window, cx);
                }
            }
            ContextMenuAction::ToggleFolderPinned { folder_id, pinned } => {
                self.set_folder_pinned(folder_id, pinned, cx);
            }
            ContextMenuAction::OpenNewTabInFolder(folder_id) => {
                if let Ok((_, effects)) = self.controller.open_tab_in_folder(folder_id, Page::Start)
                {
                    self.apply_engine_effects(effects, window, cx);
                    self.sync_active_native_page(window, cx);
                    self.sync_note_editor_for_active_tab(window, cx);
                    self.restore_address(window, cx);
                    self.focus_page(window, cx);
                    cx.notify();
                }
            }
            ContextMenuAction::RenameFolder(folder_id) => {
                let current = self
                    .controller
                    .folder(folder_id)
                    .map(|f| f.title.clone())
                    .unwrap_or_default();
                self.begin_rail_folder_prompt(
                    RailFolderPrompt::Rename { folder_id },
                    &current,
                    window,
                    cx,
                );
            }
            ContextMenuAction::ToggleFolderCollapsed(folder_id) => {
                self.toggle_folder_collapsed(folder_id, cx);
            }
            ContextMenuAction::ResetFolderPins(folder_id) => {
                if let Ok((count, effects)) = self.controller.reset_folder_pins(folder_id) {
                    self.apply_engine_effects(effects, window, cx);
                    self.sync_active_native_page(window, cx);
                    self.show_toast(
                        format!(
                            "Reset {count} {} to home URL",
                            if count == 1 { "pin" } else { "pins" }
                        ),
                        window,
                        cx,
                    );
                }
            }
            ContextMenuAction::UngroupFolder(folder_id) => {
                let title = self
                    .controller
                    .folder(folder_id)
                    .map(|f| f.title.clone())
                    .unwrap_or_else(|| "Folder".into());
                if self.controller.ungroup_folder(folder_id).is_ok() {
                    self.show_toast(format!("Ungrouped \"{title}\""), window, cx);
                }
            }
            ContextMenuAction::DeleteFolder { folder_id, .. } => {
                let title = self
                    .controller
                    .folder(folder_id)
                    .map(|f| f.title.clone())
                    .unwrap_or_else(|| "Folder".into());
                if self.controller.delete_folder(folder_id).is_ok() {
                    self.show_toast(format!("Removed folder \"{title}\""), window, cx);
                }
            }
            ContextMenuAction::ChangeWorkspaceIcon => {
                self.open_workspace_icon_picker_for_active(window, cx);
            }
            ContextMenuAction::ToggleMuteView(view_id) => {
                if view_id.raw() > 0 {
                    self.toggle_view_mute(view_id, cx);
                }
            }
            ContextMenuAction::CloseTab(tab_id) => {
                self.close_tab_by_id(tab_id, window, cx);
            }
            ContextMenuAction::CloseOtherTabs { keep_tab_id, .. } => {
                let mut closed_vids = Vec::new();
                if let Some(win) = self.controller.state().window(self.controller.window_id()) {
                    for &tid in &win.tabs {
                        if tid != keep_tab_id
                            && let Some(tab) = self.controller.tab(tid)
                            && !tab.is_pinned()
                            && let Some(vid) = tab.view_id
                        {
                            closed_vids.push(vid);
                        }
                    }
                }
                if let Ok((closed_ids, effects)) =
                    self.controller.close_other_tabs_with_ids(keep_tab_id)
                {
                    for tid in &closed_ids {
                        self.reader_snapshots.cancel_reader_for_tab(*tid);
                        if let Some(removed) = self.reader_tabs.remove(tid)
                            && let Some(req_id) = removed.pending_request_id
                        {
                            self.reader_snapshot_timeouts.remove(&req_id);
                        }
                        self.mpris.remove_tab(*tid);
                    }
                    for vid in closed_vids {
                        self.pending_reader_navigations.remove(&vid);
                        self.pending_reader_nav_timeouts.remove(&vid);
                        self.remove_reader_state_for_view(vid);
                    }
                    self.apply_engine_effects(effects, window, cx);
                    self.sync_active_native_page(window, cx);
                    self.sync_note_editor_for_active_tab(window, cx);
                    self.controller.save_session_snapshot();
                    self.focus_page(window, cx);
                    let count = closed_ids.len();
                    if count > 0 {
                        let suffix = if self.controller.is_private_workspace_active() {
                            String::new()
                        } else {
                            " · Ctrl+Shift+T to reopen".into()
                        };
                        self.show_toast(
                            format!(
                                "Closed {count} {}{suffix}",
                                if count == 1 { "tab" } else { "tabs" }
                            ),
                            window,
                            cx,
                        );
                    }
                    cx.notify();
                }
            }
            ContextMenuAction::OpenNewTab => {
                self.open_command_palette(true, window, cx);
            }
            ContextMenuAction::ReopenClosedTab => {
                self.reopen_closed_tab(window, cx);
            }
            ContextMenuAction::NewWorkspace => {
                self.open_new_workspace_prompt(window, cx);
            }
            ContextMenuAction::OpenPrivateWorkspace => {
                self.open_private_workspace(None, window, cx);
            }
            ContextMenuAction::EndPrivateWorkspace => {
                self.end_private_workspace(window, cx);
            }
            ContextMenuAction::OpenArchive => {
                self.open_archive_at_scope(ArchiveScope::Visited, window, cx);
            }
            ContextMenuAction::OpenTabOverview => {
                self.open_overlay(OverlayKind::TabOverview, window, cx);
            }
            ContextMenuAction::ToggleRail => {
                self.toggle_rail(window, cx);
            }
            ContextMenuAction::PasteAndGo => {
                if let Some(raw) = cx.read_from_clipboard().and_then(|item| item.text())
                    && let Some(page) = Page::resolve(raw.trim())
                {
                    self.navigate_to(page, window, cx);
                }
            }
            ContextMenuAction::OpenShieldSettings => {
                self.open_right_panel_tab(PanelTab::About, window, cx);
            }
        }
    }

    pub(crate) fn active_topbar_nav_state(&self) -> TopbarNavState {
        let ctrl_nav = TopbarNavState::from_controller(&self.controller);
        if let Some(view) = self.active_view() {
            TopbarNavState {
                can_go_back: ctrl_nav.can_go_back || view.back_state(),
                can_go_forward: ctrl_nav.can_go_forward || view.forward_state(),
                is_loading: ctrl_nav.is_loading || view.busy_state(),
            }
        } else {
            ctrl_nav
        }
    }

    pub(crate) fn toggle_folder_collapsed(&mut self, folder_id: FolderId, cx: &mut Context<Self>) {
        let _ = self.controller.activate_rail_entry(RailEntry::Folder {
            folder_id,
            collapsed: false,
            contains_active: false,
            item_count: 0,
        });
        self.controller.save_session_snapshot();
        cx.notify();
    }

    pub(crate) fn forget_archive_item(&mut self, entry: ArchiveEntry, cx: &mut Context<Self>) {
        let now_ms = self.now_wall_ms();
        let mut removed = false;
        if let Some(dl_id) = entry.live_download_id {
            removed |= self.controller.remove_live_download(dl_id).is_some();
        }
        if entry.scope == ArchiveScope::Downloads
            && let Some(store_id) = entry.id
        {
            removed |= self.controller.remove_download_record(store_id);
        } else if entry.scope == ArchiveScope::ReadingList
            && let Some(id) = entry.id
            && self.controller.delete_reading_item(id).unwrap_or(false)
        {
            removed = true;
        } else {
            removed |= forget_archive_entry(
                &entry,
                self.controller.store_mut(),
                &self.notes_store,
                now_ms,
            );
        }
        if removed {
            self.show_toast_bg(format!("Removed \"{}\"", entry.title), cx);
        }
        cx.notify();
    }

    // -------------------------------------------------------------------------
    // Core Shell Navigation, Tabs, Modifiers & 8-Tier Escape Stack
    // -------------------------------------------------------------------------

    fn load_details(&mut self, cx: &mut Context<Self>) {
        if self.controller.active_page() != Page::About || self.engine.is_some() {
            return;
        }
        self.engine = Some("Checking…".into());
        cx.spawn(async move |this, cx| {
            let version = cx.background_spawn(async { engine::version() }).await;
            let _ = this.update(cx, |shell, cx| {
                shell.engine = Some(version);
                cx.notify();
            });
        })
        .detach();
    }

    fn clear_synthetic_surface(&mut self, window: &mut Window) {
        if let Some(mut state) = self.synthetic_surface.take()
            && let Some(token) = state.token.take()
        {
            let _ = window.drop_image(token.image());
        }
    }

    fn sync_active_native_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active_page = self.controller.active_page();
        if active_page != Page::SurfaceTest {
            self.clear_synthetic_surface(window);
        } else if self.synthetic_surface.is_none() {
            self.synthetic_surface = Some(SyntheticSurfaceState {
                token: None,
                device_generation: 0,
                size: (0, 0),
                overlay_visible: true,
                error: None,
            });
        }
        if active_page == Page::About {
            self.load_details(cx);
        }
        self.sync_window_title(window);
    }

    pub(crate) fn editing(&self, window: &Window, cx: &App) -> bool {
        self.address_editing || self.address.focus_handle(cx).is_focused(window)
    }

    pub(crate) fn restore_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.invalid = false;
        let address = self.committed_address().to_owned();
        self.address
            .update(cx, |input, cx| input.set_value(address, window, cx));
    }

    pub(crate) fn begin_address_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        self.cancel_passkey_if_active();
        self.chrome.overlay = None;
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_address(cx));
        if self.chrome.fullscreen {
            self.chrome.fullscreen_bar_revealed = true;
        }
        self.address_editing = true;
        let current = self.committed_address().to_owned();
        self.address.update(cx, |input, cx| {
            input.set_value(current, window, cx);
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        cx.notify();
    }

    fn focus_address(&mut self, _: &FocusAddress, window: &mut Window, cx: &mut Context<Self>) {
        self.begin_address_edit(window, cx);
    }

    fn cancel_held_ctrl_hints(&mut self, cx: &mut Context<Self>) {
        self.ctrl_hint_task = None;
        if self.held_ctrl.cancel_or_hide() {
            cx.notify();
        }
    }

    fn handle_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let m = event.modifiers;

        // Commit frozen Ctrl+Tab MRU cycle cleanly when Ctrl is released.
        if !m.control
            && self.controller.mru_cycle().is_some()
            && let Ok(effects) = self.controller.commit_mru()
        {
            self.switcher_delay_task = None;
            self.chrome.switcher_visible = false;
            self.apply_engine_effects(effects, window, cx);
            self.sync_active_native_page(window, cx);
            self.sync_note_editor_for_active_tab(window, cx);
            self.focus_page(window, cx);
            cx.notify();
        }

        // Suppress held-Ctrl index badges while editing text or inside a modal/MRU cycle.
        if self.editing(window, cx)
            || self.is_right_panel_text_focused(window, cx)
            || self.chrome.overlay.is_some()
            || self.controller.mru_cycle().is_some()
        {
            self.cancel_held_ctrl_hints(cx);
            return;
        }

        match self.held_ctrl.on_modifiers_changed(
            m.control,
            m.shift,
            m.alt,
            m.platform,
            Instant::now(),
        ) {
            HeldCtrlTransition::NoChange => {}
            HeldCtrlTransition::Hide => {
                self.ctrl_hint_task = None;
                cx.notify();
            }
            HeldCtrlTransition::StartTimer(generation) => {
                self.ctrl_hint_task = Some(cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor().timer(HELD_CTRL_HINT_DELAY).await;
                    let _ = this.update(cx, |shell, cx| {
                        if shell.held_ctrl.on_timer_fired(generation, Instant::now()) {
                            cx.notify();
                        }
                    });
                }));
            }
        }
    }

    /// Explicit 8-tier Escape Stack (`BWB-1515`, `docs/right-panel.md` §5).
    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        if self.find_bar.open {
            self.close_find_in_page(window, cx);
            return;
        }
        if let Some(dt) = &mut self.devtools_drawer
            && dt.inspect_picker_active
        {
            let target_vid = dt.target_view_id;
            dt.inspect_picker_active = false;
            if let Some(host) = &self.host {
                host.send_command(&shell::host_protocol::HostCommand::SetInspectPicker {
                    target_view_id: target_vid.raw(),
                    active: false,
                });
            }
            cx.notify();
            return;
        }
        if self.chrome.overlay == Some(OverlayKind::WorkspaceDropdown)
            && self.chrome.creating_workspace
        {
            self.cancel_new_workspace_input(window, cx);
            return;
        }
        if self.find_bar.open {
            self.close_find_in_page(window, cx);
            return;
        }
        if let Some(dt) = &mut self.devtools_drawer
            && dt.inspect_picker_active
        {
            let target_vid = dt.target_view_id;
            dt.inspect_picker_active = false;
            if let Some(host) = &self.host {
                host.send_command(&shell::host_protocol::HostCommand::SetInspectPicker {
                    target_view_id: target_vid.raw(),
                    active: false,
                });
            }
            cx.notify();
            return;
        }
        if self.chrome.overlay == Some(OverlayKind::WorkspaceDropdown)
            && self.chrome.editing_workspace_icon_idx.is_some()
        {
            self.chrome.editing_workspace_icon_idx = None;
            cx.notify();
            return;
        }
        if self.chrome.rail_folder_prompt.is_some() {
            self.cancel_rail_folder_prompt(window, cx);
            return;
        }
        if self.right_panel.creating_bookmark_folder {
            self.cancel_new_bookmark_folder_input(window, cx);
            return;
        }
        if self.right_panel.editing_bookmark_folder_id.is_some()
            || self.right_panel.editing_active_bookmark_folder
        {
            self.right_panel.editing_bookmark_folder_id = None;
            self.right_panel.editing_active_bookmark_folder = false;
            cx.notify();
            return;
        }
        let layout = self.chrome_layout(window);
        let focus_region = if self.is_right_panel_text_focused(window, cx) {
            FocusRegion::RightPanel
        } else if self.rail_focus.is_focused(window) {
            FocusRegion::LeftRail
        } else {
            self.focus_region
        };

        let ctx = EscapeContext {
            ime_composing: self.page_input.read(cx).is_composing(),
            address_editing: self.editing(window, cx),
            decision_sheet_open: self
                .chrome
                .overlay
                .is_some_and(OverlayKind::is_decision_sheet),
            mru_switcher_open: self.controller.mru_cycle().is_some(),
            workspace_dropdown_open: matches!(
                self.chrome.overlay,
                Some(
                    OverlayKind::WorkspaceDropdown
                        | OverlayKind::DownloadPopover
                        | OverlayKind::MediaPopover
                        | OverlayKind::ContextMenu
                )
            ),
            palette_open: matches!(
                self.chrome.overlay,
                Some(OverlayKind::Palette | OverlayKind::ShortcutGuide)
            ),
            archive_open: self.chrome.overlay == Some(OverlayKind::Archive),
            peek_open: self.chrome.peek_open,
            tab_overview_open: matches!(
                self.chrome.overlay,
                Some(OverlayKind::TabOverview | OverlayKind::Settings)
            ),
            rail_presentation: layout.rail_presentation,
            right_panel_presentation: layout.right_panel_presentation,
            focus_region,
            fullscreen: self.chrome.fullscreen,
        };

        match resolve_escape_action(ctx) {
            EscapeAction::CancelImeComposition => {
                // Propagate Escape to the active IME surface (e.g., Mozc preedit in PageInput).
                cx.propagate();
            }
            EscapeAction::CancelAddressEdit => {
                self.address_editing = false;
                self.chrome.fullscreen_bar_revealed = false;
                self.restore_address(window, cx);
                if self.active_view().is_some() && !self.is_active_tab_in_reader() {
                    let restored = self
                        .page_input
                        .update(cx, |p, cx| p.resume_from_address(window, cx));
                    if !restored {
                        self.focus_page(window, cx);
                    }
                } else {
                    self.focus_page(window, cx);
                }
                cx.notify();
            }
            EscapeAction::DismissDecisionSheet
            | EscapeAction::DismissWorkspaceDropdown
            | EscapeAction::DismissPalette
            | EscapeAction::DismissArchive
            | EscapeAction::DismissTabOverview => {
                self.dismiss_overlay(None, window, cx);
            }
            EscapeAction::CancelMruSwitcher => {
                self.cancel_mru_cycle();
                cx.notify();
            }
            EscapeAction::DismissPeek => {
                self.chrome.peek_open = false;
                cx.notify();
            }
            EscapeAction::CloseLeftRailOverlay => {
                self.controller.set_rail_folded(true);
                cx.notify();
            }
            EscapeAction::RestoreMaximizedRightPanel => {
                // Tier 7: Maximized panel restores cleanly to drawer width (does NOT close!).
                self.right_panel.restore_from_maximize();
                cx.notify();
            }
            EscapeAction::CloseOverlayRightPanel => {
                // Tier 7: Overlaid right panel closes cleanly.
                self.close_right_panel(window, cx);
            }
            EscapeAction::ReturnFocusFromDockedPanelToPage => {
                // Tier 8: Docked right panel returns keyboard focus to page WITHOUT closing!
                self.focus_page(window, cx);
                cx.notify();
            }
            EscapeAction::ExitFullscreen => {
                self.toggle_fullscreen(window, cx);
            }
            EscapeAction::ForwardToPage => {
                // Tier 8: Focus is in page — stop active load if loading and forward Escape cleanly!
                if self.active_busy() {
                    self.stop_active_tab(window, cx);
                }
                self.cancel_page_capture();
                self.send_active(Control::DismissPopup);
                if self.active_view().is_some() && !self.is_active_tab_in_reader() {
                    cx.propagate();
                    return;
                }
                self.focus.focus(window, cx);
                cx.notify();
            }
        }
    }

    fn quit_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.controller.save_session_snapshot();
        self.agent_tab.shutdown();
        self.private_step_guard.set_active(false);
        let _ = self.mpris.begin_shutdown();
        self.shutdown_all_views(window, cx);
        self.clear_synthetic_surface(window);
        window.remove_window();
    }

    pub(crate) fn navigate_to(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_passkey_if_active();
        self.chrome.overlay = None;
        self.address_editing = false;
        self.chrome.fullscreen_bar_revealed = false;
        if let Some(tid) = self.controller.active_tab_id() {
            self.reader_snapshots.cancel_reader_for_tab(tid);
            if let Some(removed) = self.reader_tabs.remove(&tid) {
                if let Some(req_id) = removed.pending_request_id {
                    self.reader_snapshot_timeouts.remove(&req_id);
                }
                if removed.cef_hidden
                    && let Some(vid) = self.controller.active_view_id()
                {
                    self.set_cef_view_hidden_for_reader(vid, false, window);
                }
            }
        }
        if let Some(vid) = self.controller.active_view_id() {
            self.invalidate_reader_snapshot_for_view(vid);
        }
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.navigate_active(page) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.sync_note_editor_for_active_tab(window, cx);
        self.controller.save_session_snapshot();
        self.restore_address(window, cx);
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn navigate_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_passkey_if_active();
        self.chrome.overlay = None;
        if let Some(vid) = self.controller.active_view_id() {
            self.invalidate_reader_snapshot_for_view(vid);
        }
        if self.is_active_tab_in_reader() {
            self.arm_sticky_reader_for_active_tab(window, cx);
        }
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.go_back_active() {
            self.apply_engine_effects(effects, window, cx);
        }
        self.restore_address(window, cx);
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn navigate_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_passkey_if_active();
        self.chrome.overlay = None;
        if let Some(vid) = self.controller.active_view_id() {
            self.invalidate_reader_snapshot_for_view(vid);
        }
        if self.is_active_tab_in_reader() {
            self.arm_sticky_reader_for_active_tab(window, cx);
        }
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.go_forward_active() {
            self.apply_engine_effects(effects, window, cx);
        }
        self.restore_address(window, cx);
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn reload_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_passkey_if_active();
        self.chrome.overlay = None;
        if let Some(vid) = self.controller.active_view_id() {
            self.invalidate_reader_snapshot_for_view(vid);
        }
        if self.is_active_tab_in_reader() {
            self.arm_sticky_reader_for_active_tab(window, cx);
        }
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.reload_active() {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.restore_address(window, cx);
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn stop_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        if let Ok(effects) = self.controller.stop_load_active() {
            self.apply_engine_effects(effects, window, cx);
        }
        cx.notify();
    }

    pub(crate) fn open_new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_passkey_if_active();
        self.chrome.overlay = None;
        self.suspend_page_interaction(window, cx);
        let opener = self.controller.active_tab_id();
        if let Ok((_, effects)) = self.controller.open_new_tab(Page::Start, opener, true) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.sync_note_editor_for_active_tab(window, cx);
        self.controller.save_session_snapshot();
        self.begin_address_edit(window, cx);
    }

    pub(crate) fn activate_tab_by_id(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        if self
            .chrome
            .overlay
            .is_some_and(OverlayKind::is_full_viewport_page)
        {
            self.chrome.overlay = None;
        }
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.activate_tab(tab_id) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.sync_note_editor_for_active_tab(window, cx);
        self.controller.save_session_snapshot();
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn activate_pin(
        &mut self,
        pin_id: PinId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        if self
            .chrome
            .overlay
            .is_some_and(OverlayKind::is_full_viewport_page)
        {
            self.chrome.overlay = None;
        }
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.activate_rail_entry(RailEntry::Pin(pin_id)) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.sync_note_editor_for_active_tab(window, cx);
        self.controller.save_session_snapshot();
        self.focus_page(window, cx);
        cx.notify();
    }

    fn activate_rail_slot(&mut self, slot: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        if self
            .chrome
            .overlay
            .is_some_and(OverlayKind::is_full_viewport_page)
        {
            self.chrome.overlay = None;
        }
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.activate_rail_slot(slot) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.sync_note_editor_for_active_tab(window, cx);
        self.controller.save_session_snapshot();
        self.focus_page(window, cx);
        cx.notify();
    }

    fn step_rail_tab(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        if self
            .chrome
            .overlay
            .is_some_and(OverlayKind::is_full_viewport_page)
        {
            self.chrome.overlay = None;
        }
        self.suspend_page_interaction(window, cx);
        if let Ok(effects) = self.controller.step_rail_tab(forward) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.sync_note_editor_for_active_tab(window, cx);
        self.controller.save_session_snapshot();
        self.focus_page(window, cx);
        cx.notify();
    }

    fn step_mru(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        let was_active = self.controller.mru_cycle().is_some();
        if self.controller.begin_or_step_mru(forward).is_some() {
            if was_active {
                self.switcher_delay_task = None;
                self.chrome.switcher_visible = true;
                cx.notify();
            } else {
                // 130 ms show delay so quick single Ctrl+Tab taps switch cleanly without flashing!
                self.chrome.switcher_visible = false;
                self.switcher_delay_task = Some(cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(130))
                        .await;
                    let _ = this.update(cx, |shell, cx| {
                        if shell.controller.mru_cycle().is_some() {
                            shell.chrome.switcher_visible = true;
                            cx.notify();
                        }
                    });
                }));
            }
        }
    }

    pub(crate) fn close_tab_by_id(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        self.reader_snapshots.cancel_reader_for_tab(tab_id);
        if let Some(removed) = self.reader_tabs.remove(&tab_id)
            && let Some(req_id) = removed.pending_request_id
        {
            self.reader_snapshot_timeouts.remove(&req_id);
        }
        if let Some(vid) = self.controller.tab(tab_id).and_then(|t| t.view_id) {
            self.pending_reader_navigations.remove(&vid);
            self.pending_reader_nav_timeouts.remove(&vid);
            self.remove_reader_state_for_view(vid);
        }
        self.mpris.remove_tab(tab_id);
        self.suspend_page_interaction(window, cx);
        let was_private_workspace = self.controller.is_private_workspace_active();
        match self.controller.close_tab(tab_id) {
            Ok((next_tab, effects)) => {
                self.apply_engine_effects(effects, window, cx);
                if next_tab.is_none() && self.controller.tab_count() == 0 {
                    if was_private_workspace {
                        self.end_private_workspace(window, cx);
                        return;
                    }
                    self.quit_window(window, cx);
                    return;
                }
                self.sync_active_native_page(window, cx);
                self.sync_note_editor_for_active_tab(window, cx);
                self.controller.save_session_snapshot();
                if self.chrome.overlay == Some(OverlayKind::TabOverview) {
                    self.overview_filter_input
                        .update(cx, |input, cx| input.focus(window, cx));
                } else {
                    self.focus_page(window, cx);
                }
                cx.notify();
            }
            Err(_) => {
                if self.controller.tab_count() == 0 {
                    self.quit_window(window, cx);
                }
            }
        }
    }

    fn close_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(active_id) = self.controller.active_tab_id() {
            self.close_tab_by_id(active_id, window, cx);
        } else {
            self.quit_window(window, cx);
        }
    }

    fn reopen_closed_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_passkey_if_active();
        self.chrome.overlay = None;
        self.suspend_page_interaction(window, cx);
        if let Ok(Some((_, effects))) = self.controller.reopen_closed_tab() {
            self.apply_engine_effects(effects, window, cx);
            self.sync_active_native_page(window, cx);
            self.sync_note_editor_for_active_tab(window, cx);
            self.controller.save_session_snapshot();
            self.focus_page(window, cx);
            cx.notify();
        }
    }

    pub(crate) fn move_tab_to_workspace(
        &mut self,
        tab_id: TabId,
        target_workspace_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_reader_scroll_inertia();
        if let Some(vid) = self.controller.tab(tab_id).and_then(|t| t.view_id) {
            self.pending_reader_navigations.remove(&vid);
            self.pending_reader_nav_timeouts.remove(&vid);
        }
        self.suspend_page_interaction(window, cx);
        match self
            .controller
            .move_tab_to_workspace(tab_id, target_workspace_index)
        {
            Ok((dest_name, effects)) => {
                self.apply_engine_effects(effects, window, cx);
                self.sync_active_native_page(window, cx);
                self.sync_note_editor_for_active_tab(window, cx);
                self.restore_address(window, cx);
                self.focus_page(window, cx);
                self.show_toast(format!("Moved tab to {dest_name}"), window, cx);
                cx.notify();
            }
            Err(_) => {
                self.show_toast("Cannot move private tab to another workspace", window, cx);
            }
        }
    }

    pub(crate) fn open_private_workspace(
        &mut self,
        initial_page: Option<Page>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        self.cancel_reader_scroll_inertia();
        self.chrome.overlay = None;
        self.chrome.workspace_dropdown_hovered = None;
        self.suspend_page_interaction(window, cx);
        let effects = self
            .controller
            .switch_or_create_private_workspace(initial_page);
        self.apply_engine_effects(effects, window, cx);
        self.sync_active_native_page(window, cx);
        self.sync_note_editor_for_active_tab(window, cx);
        self.restore_address(window, cx);
        self.focus_page(window, cx);
        self.show_toast("Private workspace · ephemeral, not saved", window, cx);
        cx.notify();
    }

    pub(crate) fn end_private_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        self.cancel_reader_scroll_inertia();
        if self.find_bar.open {
            self.close_find_in_page(window, cx);
            return;
        }
        if let Some(dt) = &mut self.devtools_drawer
            && dt.inspect_picker_active
        {
            let target_vid = dt.target_view_id;
            dt.inspect_picker_active = false;
            if let Some(host) = &self.host {
                host.send_command(&shell::host_protocol::HostCommand::SetInspectPicker {
                    target_view_id: target_vid.raw(),
                    active: false,
                });
            }
            cx.notify();
            return;
        }
        if self.chrome.overlay == Some(OverlayKind::WorkspaceDropdown) {
            self.chrome.overlay = None;
        }
        self.suspend_page_interaction(window, cx);
        let (closed_ids, effects) = self.controller.end_private_workspace();
        for tid in &closed_ids {
            self.reader_snapshots.cancel_reader_for_tab(*tid);
            if let Some(removed) = self.reader_tabs.remove(tid)
                && let Some(req_id) = removed.pending_request_id
            {
                self.reader_snapshot_timeouts.remove(&req_id);
            }
            self.mpris.remove_tab(*tid);
        }
        self.reader_images.clear_private();
        self.apply_engine_effects(effects, window, cx);
        self.sync_active_native_page(window, cx);
        self.sync_note_editor_for_active_tab(window, cx);
        self.restore_address(window, cx);
        self.focus_page(window, cx);
        self.show_toast("Private session ended and cleared", window, cx);
        cx.notify();
    }

    pub(crate) fn focus_tab_pane_if_split(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Ok(effects) = self.controller.focus_tab_if_in_active_split(tab_id)
            && !effects.is_empty()
        {
            self.apply_engine_effects(effects, window, cx);
            self.sync_active_native_page(window, cx);
            self.sync_note_editor_for_active_tab(window, cx);
            self.restore_address(window, cx);
            cx.notify();
        }
    }

    pub(crate) fn unsplit_active_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.split_resize_drag = None;
        if let Ok(effects) = self.controller.unsplit_active() {
            self.apply_engine_effects(effects, window, cx);
            self.sync_active_native_page(window, cx);
            self.sync_note_editor_for_active_tab(window, cx);
            self.controller.save_session_snapshot();
            self.focus_page(window, cx);
            cx.notify();
        }
    }

    pub(crate) fn swap_split_panes(&mut self, cx: &mut Context<Self>) {
        if self.controller.swap_split_panes().is_ok() {
            self.controller.save_session_snapshot();
            cx.notify();
        }
    }

    pub(crate) fn flip_split_axis(&mut self, cx: &mut Context<Self>) {
        if self.controller.flip_split_axis().is_ok() {
            self.controller.save_session_snapshot();
            cx.notify();
        }
    }

    pub(crate) fn update_split_divider_drag(
        &mut self,
        pos: Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((start_coord, start_ratio, span, axis)) = self.split_resize_drag else {
            return false;
        };
        let cur = match axis {
            SplitAxis::Horizontal => f32::from(pos.x),
            SplitAxis::Vertical => f32::from(pos.y),
        };
        let delta = (cur - start_coord) / span.max(100.0);
        let _ = self.controller.set_split_ratio(start_ratio + delta);
        cx.notify();
        true
    }

    pub(crate) fn finish_split_divider_drag(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.split_resize_drag.take().is_some() {
            self.controller.save_session_snapshot();
            cx.notify();
            true
        } else {
            false
        }
    }

    fn render_tab_viewport(
        &mut self,
        tab_id: TabId,
        is_focused_pane: bool,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(reader_state) = self.reader_tabs.get(&tab_id) {
            return render_reader_viewport(tab_id, reader_state, &self.reader_images, theme, cx);
        }
        let page = self
            .controller
            .tab(tab_id)
            .map(|t| Page::from_stored_url(&t.current_url))
            .unwrap_or(Page::Start);
        let has_view = self
            .controller
            .tab(tab_id)
            .and_then(|t| t.view_id)
            .is_some_and(|vid| self.views.contains_key(&vid));
        if has_view || (is_focused_pane && self.active_view_error().is_some()) {
            self.render_web_viewport_for_tab(tab_id, is_focused_pane, theme, window, cx)
        } else {
            match page {
                Page::SurfaceTest => self.render_surface_test_viewport(theme, window, cx),
                Page::Start | Page::About => {
                    self.render_native_start_or_about(&page, theme, window, cx)
                }
                Page::Web(_) => {
                    self.render_web_viewport_for_tab(tab_id, is_focused_pane, theme, window, cx)
                }
            }
        }
    }

    fn render_split_pane_chrome(
        &self,
        tab_id: TabId,
        pane: SplitPane,
        is_focused: bool,
        show_controls: bool,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (title, url) = self
            .controller
            .tab(tab_id)
            .map(|t| {
                (
                    tab_display_label(&t.title, &t.current_url),
                    t.current_url.clone(),
                )
            })
            .unwrap_or_else(|| ("Tab".into(), String::new()));
        let host = host_from_url(&url);
        let label = if host.is_empty() || title.eq_ignore_ascii_case(&host) {
            title
        } else {
            format!("{title} · {host}")
        };
        let hover_bg = theme.hover_fill();
        let pane_tag = match pane {
            SplitPane::Primary => 1usize,
            SplitPane::Secondary => 2usize,
        };
        div()
            .id(("split-pane-header", pane_tag))
            .flex_none()
            .w_full()
            .h(px(26.))
            .px(px(10.))
            .bg(rgb(theme.field))
            .border_b_1()
            .border_color(rgb(if is_focused {
                theme.accent
            } else {
                theme.hairline
            }))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    this.focus_tab_pane_if_split(tab_id, window, cx);
                    this.focus_page(window, cx);
                }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().flex_none().w(px(6.)).h(px(6.)).rounded_full().bg(rgb(
                        if is_focused {
                            theme.accent
                        } else {
                            theme.muted
                        },
                    )))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(theme.text_meta()))
                            .when(is_focused, |t| t.font_weight(FontWeight::MEDIUM))
                            .text_color(rgb(if is_focused {
                                theme.foreground
                            } else {
                                theme.muted
                            }))
                            .child(label),
                    ),
            )
            .when(show_controls, |bar| {
                bar.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .child(
                            div()
                                .id("split-pane-swap")
                                .role(Role::Button)
                                .aria_label("Swap split panes")
                                .px(px(5.))
                                .py(px(1.5))
                                .rounded(px(4.))
                                .cursor_pointer()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .hover(move |s| {
                                    s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground))
                                })
                                .tooltip(keybind_tooltip("Swap panes", None, theme))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|this, _, _, cx| this.swap_split_panes(cx)))
                                .child("Swap"),
                        )
                        .child(
                            div()
                                .id("split-pane-flip")
                                .role(Role::Button)
                                .aria_label("Flip split layout")
                                .px(px(5.))
                                .py(px(1.5))
                                .rounded(px(4.))
                                .cursor_pointer()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .hover(move |s| {
                                    s.bg(rgb(hover_bg)).text_color(rgb(theme.foreground))
                                })
                                .tooltip(keybind_tooltip(
                                    "Toggle side-by-side / stacked",
                                    None,
                                    theme,
                                ))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|this, _, _, cx| this.flip_split_axis(cx)))
                                .child(icon_svg(Icon::SplitView, 12., theme.muted)),
                        )
                        .child(
                            div()
                                .id("split-pane-unsplit")
                                .role(Role::Button)
                                .aria_label("Close split view")
                                .w(px(20.))
                                .h(px(20.))
                                .rounded(px(4.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .tooltip(keybind_tooltip("Close split view", None, theme))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.unsplit_active_view(window, cx);
                                }))
                                .child(icon_svg(Icon::Close, 12., theme.muted)),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_split_viewport(
        &mut self,
        split: shell::cef_engine::ActiveSplitInfo,
        page_bounds: omasium::geometry::PageBounds,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        const DIVIDER_HIT: f32 = 5.0;
        let horizontal = split.axis == SplitAxis::Horizontal;
        let span = if horizontal {
            (page_bounds.width - DIVIDER_HIT).max(200.0)
        } else {
            (page_bounds.height - DIVIDER_HIT).max(200.0)
        };
        let primary_px = (span * split.ratio).round().max(120.0);
        let primary_focused = split.focused == SplitPane::Primary;
        let secondary_focused = split.focused == SplitPane::Secondary;

        let primary_header = self.render_split_pane_chrome(
            split.primary,
            SplitPane::Primary,
            primary_focused,
            false,
            theme,
            cx,
        );
        let secondary_header = self.render_split_pane_chrome(
            split.secondary,
            SplitPane::Secondary,
            secondary_focused,
            true,
            theme,
            cx,
        );
        let primary_content =
            self.render_tab_viewport(split.primary, primary_focused, theme, window, cx);
        let secondary_content =
            self.render_tab_viewport(split.secondary, secondary_focused, theme, window, cx);

        let ratio = split.ratio;
        let axis = split.axis;
        let divider_cursor = if horizontal {
            CursorStyle::ResizeLeftRight
        } else {
            CursorStyle::ResizeUpDown
        };
        let accent = theme.accent;
        let hairline = theme.hairline;

        let divider = div()
            .id("split-pane-divider")
            .flex_none()
            .when(horizontal, |d| d.w(px(DIVIDER_HIT)).h_full())
            .when(!horizontal, |d| d.h(px(DIVIDER_HIT)).w_full())
            .bg(rgb(theme.background))
            .cursor(divider_cursor)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    if event.click_count >= 2 {
                        let _ = this.controller.reset_split_ratio();
                        this.controller.save_session_snapshot();
                        this.split_resize_drag = None;
                        cx.notify();
                        return;
                    }
                    let start = if axis == SplitAxis::Horizontal {
                        f32::from(event.position.x)
                    } else {
                        f32::from(event.position.y)
                    };
                    this.split_resize_drag = Some((start, ratio, span, axis));
                }),
            )
            .child(
                div()
                    .when(horizontal, |line| line.w(px(1.)).h_full())
                    .when(!horizontal, |line| line.h(px(1.)).w_full())
                    .bg(rgb(if self.split_resize_drag.is_some() {
                        accent
                    } else {
                        hairline
                    })),
            );

        let primary_pane = div()
            .id("split-pane-primary")
            .flex_none()
            .when(horizontal, |p| p.w(px(primary_px)).h_full())
            .when(!horizontal, |p| p.h(px(primary_px)).w_full())
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(primary_header)
            .child(primary_content);

        let secondary_pane = div()
            .id("split-pane-secondary")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .w_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(secondary_header)
            .child(secondary_content);

        div()
            .id("split-viewport")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .flex()
            .when(horizontal, |el| el.flex_row())
            .when(!horizontal, |el| el.flex_col())
            .child(primary_pane)
            .child(divider)
            .child(secondary_pane)
            .into_any_element()
    }

    // -------------------------------------------------------------------------
    // Wave 1 · Docked Chromium DevTools, Inspect Element, Find, Source, Print/PDF,
    //          Rail Drag-and-Drop, Site Permissions & Multi-Profile Isolation
    // -------------------------------------------------------------------------

    pub(crate) fn toggle_devtools(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target_vid) = self.controller.active_view_id() else {
            self.show_toast("DevTools requires an active web page", window, cx);
            return;
        };
        if self
            .devtools_drawer
            .is_some_and(|d| d.target_view_id == target_vid)
        {
            self.close_devtools(window, cx);
            return;
        }
        self.open_devtools_for_view(target_vid, None, window, cx);
    }

    pub(crate) fn inspect_element_at(
        &mut self,
        target_vid: ViewId,
        x: i32,
        y: i32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_devtools_for_view(target_vid, Some((x, y)), window, cx);
    }

    fn open_devtools_for_view(
        &mut self,
        target_vid: ViewId,
        inspect_at: Option<(i32, i32)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.views.contains_key(&target_vid) {
            self.show_toast("DevTools requires a live web page", window, cx);
            return;
        }
        // Exit Reader Mode automatically when inspecting the underlying web page.
        if self.is_active_tab_in_reader() {
            self.toggle_reader_mode(window, cx);
        }
        if let Some(existing) = self.devtools_drawer {
            if existing.target_view_id == target_vid {
                if let (Some((x, y)), Some(host)) = (inspect_at, &self.host) {
                    host.send_command(&shell::host_protocol::HostCommand::InspectElementAt {
                        target_view_id: target_vid.raw(),
                        x,
                        y,
                    });
                }
                if let Some(dt) = &mut self.devtools_drawer {
                    dt.focused = true;
                }
                self.bind_page_input_for_active_view(window, cx);
                cx.notify();
                return;
            }
            // Switching DevTools to a different tab: close previous target's DevTools cleanly.
            self.close_devtools(window, cx);
        }

        let dock = DevToolsDock::Bottom;
        let bounds = self.chrome_layout(window).page_bounds;
        let dt_layout = omasium::PageLayout::new(1, bounds, window.scale_factor());
        let devtools_vid = self.controller.allocate_auxiliary_view_id();
        let target_fps = omasium::DEFAULT_FRAME_RATE;
        let mut drawer = DevToolsDrawerState::new(target_vid, devtools_vid, dock);
        drawer.focused = false;
        self.devtools_drawer = Some(drawer);
        if let Some(host) = &self.host {
            host.bind_view(devtools_vid);
            host.send_command(&shell::host_protocol::HostCommand::OpenDevTools {
                target_view_id: target_vid.raw(),
                devtools_view_id: devtools_vid.raw(),
                layout: dt_layout,
                target_fps,
                inspect_at,
            });
        }
        cx.notify();
    }

    pub(crate) fn close_devtools(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dt) = self.devtools_drawer.take() else {
            return;
        };
        self.devtools_resize_drag = None;
        if let Some(host) = &self.host {
            if dt.inspect_picker_active {
                host.send_command(&shell::host_protocol::HostCommand::SetInspectPicker {
                    target_view_id: dt.target_view_id.raw(),
                    active: false,
                });
            }
            host.send_command(&shell::host_protocol::HostCommand::CloseDevTools {
                target_view_id: dt.target_view_id.raw(),
            });
            host.unbind_view(dt.devtools_view_id);
        }
        self.teardown_devtools_surface(dt.devtools_view_id, window, cx);
        self.focus_page(window, cx);
        cx.notify();
    }

    #[allow(dead_code)]
    pub(crate) fn set_devtools_dock(&mut self, dock: DevToolsDock, cx: &mut Context<Self>) {
        if let Some(dt) = &mut self.devtools_drawer {
            dt.dock = dock;
            dt.size_px = dock.default_size_px();
            cx.notify();
        }
    }

    pub(crate) fn toggle_inspect_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target_vid) = self.controller.active_view_id() else {
            return;
        };
        if self
            .devtools_drawer
            .is_none_or(|d| d.target_view_id != target_vid)
        {
            self.open_devtools_for_view(target_vid, None, window, cx);
        }
        let next_active = if let Some(dt) = &mut self.devtools_drawer {
            dt.inspect_picker_active = !dt.inspect_picker_active;
            if dt.inspect_picker_active {
                dt.focused = false;
            }
            dt.inspect_picker_active
        } else {
            false
        };
        if let Some(host) = &self.host {
            host.send_command(&shell::host_protocol::HostCommand::SetInspectPicker {
                target_view_id: target_vid.raw(),
                active: next_active,
            });
        }
        self.bind_page_input_for_active_view(window, cx);
        if next_active {
            self.show_toast("Click any element on the page to inspect it", window, cx);
        }
        cx.notify();
    }

    pub(crate) fn handle_devtools_state_changed(
        &mut self,
        target_vid: ViewId,
        devtools_vid: ViewId,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !open {
            if self.devtools_drawer.is_some_and(|d| {
                d.devtools_view_id == devtools_vid || d.target_view_id == target_vid
            }) {
                self.devtools_drawer = None;
                self.devtools_resize_drag = None;
            }
            self.teardown_devtools_surface(devtools_vid, window, cx);
            cx.notify();
            return;
        }
        if let Some(dt) = &mut self.devtools_drawer
            && dt.target_view_id == target_vid
        {
            dt.devtools_view_id = devtools_vid;
            self.bind_page_input_for_active_view(window, cx);
            cx.notify();
        }
    }

    pub(crate) fn update_devtools_divider_drag(
        &mut self,
        pos: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((start_coord, start_size, dock)) = self.devtools_resize_drag else {
            return false;
        };
        let current = match dock {
            DevToolsDock::Bottom => f32::from(pos.y),
            DevToolsDock::Right => f32::from(pos.x),
        };
        let delta = start_coord - current;
        if let Some(dt) = &mut self.devtools_drawer {
            let max_px = match dock {
                DevToolsDock::Bottom => 720.0,
                DevToolsDock::Right => 960.0,
            };
            dt.size_px = (start_size + delta).clamp(dock.min_size_px(), max_px);
            cx.notify();
        }
        true
    }

    pub(crate) fn finish_devtools_divider_drag(&mut self, cx: &mut Context<Self>) -> bool {
        if self.devtools_resize_drag.take().is_some() {
            cx.notify();
            true
        } else {
            false
        }
    }

    fn render_with_devtools_drawer(
        &mut self,
        page_content: AnyElement,
        dt: DevToolsDrawerState,
        _page_bounds: omasium::geometry::PageBounds,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let target_host = self
            .controller
            .active_tab()
            .map(|t| host_from_url(&t.current_url))
            .unwrap_or_default();
        let header = render_devtools_header(dt, &target_host, theme, cx);

        div()
            .id("viewport-with-devtools")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .w_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .w_full()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(page_content),
            )
            .into_any_element()
    }

    pub(crate) fn open_find_in_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find_bar.open = true;
        let existing = self.find_bar.query.clone();
        self.find_input.update(cx, |input, cx| {
            input.set_value(existing.clone(), window, cx);
            input.focus(window, cx);
        });
        if !existing.is_empty() {
            self.run_find_in_page(true, false, cx);
        }
        cx.notify();
    }

    pub(crate) fn close_find_in_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.find_bar.open {
            return;
        }
        self.find_bar.open = false;
        self.find_bar.reset_results();
        if let Some(vid) = self.controller.active_view_id()
            && let Some(host) = &self.host
        {
            host.send_command(&shell::host_protocol::HostCommand::StopFinding {
                view_id: vid.raw(),
                clear_selection: true,
            });
        }
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn run_find_in_page(
        &mut self,
        forward: bool,
        find_next: bool,
        cx: &mut Context<Self>,
    ) {
        let query = self.find_input.read(cx).value().to_string();
        self.find_bar.query = query.clone();
        if query.is_empty() {
            self.find_bar.reset_results();
            if let Some(vid) = self.controller.active_view_id()
                && let Some(host) = &self.host
            {
                host.send_command(&shell::host_protocol::HostCommand::StopFinding {
                    view_id: vid.raw(),
                    clear_selection: true,
                });
            }
            cx.notify();
            return;
        }
        if self.is_active_tab_in_reader()
            && let Some(tid) = self.controller.active_tab_id()
            && let Some(rt) = self.reader_tabs.get(&tid)
        {
            let count = count_text_matches(&rt.result.markdown, &query, self.find_bar.match_case);
            self.find_bar.total_matches = count;
            self.find_bar.has_result = true;
            self.find_bar.active_match = if count == 0 {
                0
            } else if !find_next || self.find_bar.active_match == 0 {
                1
            } else if forward {
                (self.find_bar.active_match % count) + 1
            } else if self.find_bar.active_match <= 1 {
                count
            } else {
                self.find_bar.active_match - 1
            };
            cx.notify();
            return;
        }
        if let Some(vid) = self.controller.active_view_id()
            && let Some(host) = &self.host
        {
            host.send_command(&shell::host_protocol::HostCommand::FindInPage {
                view_id: vid.raw(),
                search_text: query,
                forward,
                match_case: self.find_bar.match_case,
                find_next,
            });
        }
        cx.notify();
    }

    pub(crate) fn step_find_in_page(&mut self, forward: bool, cx: &mut Context<Self>) {
        if !self.find_bar.open || self.find_bar.query.is_empty() {
            return;
        }
        self.run_find_in_page(forward, true, cx);
    }

    pub(crate) fn toggle_find_match_case(&mut self, cx: &mut Context<Self>) {
        self.find_bar.match_case = !self.find_bar.match_case;
        if self.find_bar.open && !self.find_bar.query.is_empty() {
            self.run_find_in_page(true, false, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn open_active_view_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(url) = self.controller.active_tab().map(|t| t.current_url.clone()) else {
            return;
        };
        self.open_view_source_url(&url, window, cx);
    }

    pub(crate) fn open_view_source_url(
        &mut self,
        raw_url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed = raw_url.trim();
        let target = if trimmed.starts_with("view-source:") {
            trimmed.to_owned()
        } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            format!("view-source:{trimmed}")
        } else {
            self.show_toast("View Source is available on web pages", window, cx);
            return;
        };
        if let Some(route) = Route::resolve_navigable(&target) {
            self.open_page_in_new_tab(Page::Web(route), window, cx);
        }
    }

    pub(crate) fn print_active_page_to_pdf(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(vid) = self.controller.active_view_id() else {
            self.show_toast("Print to PDF requires an active web page", window, cx);
            return;
        };
        let Some(host) = &self.host else {
            self.show_toast("CEF engine is not active", window, cx);
            return;
        };
        let title_slug: String = self
            .controller
            .active_tab()
            .map(|t| t.title.clone())
            .unwrap_or_else(|| "page".to_owned())
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect::<String>()
            .trim_matches('-')
            .chars()
            .take(48)
            .collect();
        let stem = if title_slug.is_empty() {
            "omasium-page"
        } else {
            title_slug.as_str()
        };
        let downloads_dir = std::env::var_os("OMASIUM_DOWNLOADS_DIR")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::home_dir().map(|h| h.join("Downloads")))
            .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
        let ts = self.now_wall_ms() / 1000;
        let out_path = downloads_dir.join(format!("{stem}-{ts}.pdf"));
        let req_id = self.next_pdf_request_id;
        self.next_pdf_request_id = self.next_pdf_request_id.saturating_add(1);
        host.send_command(&shell::host_protocol::HostCommand::PrintToPdf {
            view_id: vid.raw(),
            request_id: req_id,
            path: out_path.to_string_lossy().into_owned(),
            landscape: false,
            print_background: true,
        });
        self.show_toast(
            format!(
                "Exporting PDF to {}…",
                out_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Downloads")
            ),
            window,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resolve_before_unload(
        &mut self,
        view_id: ViewId,
        allow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .pending_before_unload
            .is_some_and(|(v, _)| v == view_id)
        {
            self.pending_before_unload = None;
        }
        let fx = self.controller.respond_before_unload(view_id, allow);
        self.apply_engine_effects(fx, window, cx);
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_site_permission_requested(
        &mut self,
        prompt_id: u64,
        view_id: ViewId,
        origin: String,
        permissions: Vec<String>,
        is_media: bool,
        raw_mask: u32,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (profile_id, profile_name, is_private) = self.controller.profile_info_for_view(view_id);
        // Auto-answer immediately when all requested permissions already have a saved decision.
        if !is_private && !permissions.is_empty() {
            let mut all_allowed = true;
            let mut any_denied = false;
            for perm in &permissions {
                match self
                    .controller
                    .site_permission_for_view(view_id, &origin, perm)
                {
                    Some(omasium_store::SitePermissionDecision::Allow) => {}
                    Some(omasium_store::SitePermissionDecision::Deny) => {
                        any_denied = true;
                        all_allowed = false;
                    }
                    None => {
                        all_allowed = false;
                    }
                }
            }
            if any_denied || all_allowed {
                if let Some(host) = &self.host {
                    host.send_command(&shell::host_protocol::HostCommand::RespondPermission {
                        prompt_id,
                        allow: all_allowed && !any_denied,
                        granted_media_mask: if all_allowed && is_media { raw_mask } else { 0 },
                    });
                }
                return;
            }
        }
        self.pending_permissions
            .retain(|p| p.prompt_id != prompt_id);
        self.pending_permissions.push(PendingPermissionPrompt {
            prompt_id,
            view_id,
            profile_id,
            profile_name,
            origin,
            permissions,
            is_media,
            raw_mask,
            is_private,
        });
        cx.notify();
    }

    pub(crate) fn resolve_permission_prompt(
        &mut self,
        prompt_id: u64,
        allow: bool,
        persist: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(pos) = self
            .pending_permissions
            .iter()
            .position(|p| p.prompt_id == prompt_id)
        else {
            return;
        };
        let prompt = self.pending_permissions.remove(pos);
        if persist && !prompt.is_private {
            let decision = if allow {
                omasium_store::SitePermissionDecision::Allow
            } else {
                omasium_store::SitePermissionDecision::Deny
            };
            for perm in &prompt.permissions {
                self.controller.record_site_permission(
                    &prompt.profile_id,
                    &prompt.origin,
                    perm,
                    decision,
                    prompt.is_private,
                );
            }
        }
        if let Some(host) = &self.host {
            host.send_command(&shell::host_protocol::HostCommand::RespondPermission {
                prompt_id,
                allow,
                granted_media_mask: if allow && prompt.is_media {
                    prompt.raw_mask
                } else {
                    0
                },
            });
        }
        cx.notify();
    }

    pub(crate) fn update_saved_site_permission(
        &mut self,
        profile_id: &str,
        origin: &str,
        permission: &str,
        decision: omasium_store::SitePermissionDecision,
        cx: &mut Context<Self>,
    ) {
        self.controller
            .record_site_permission(profile_id, origin, permission, decision, false);
        cx.notify();
    }

    pub(crate) fn revoke_saved_site_permission(
        &mut self,
        profile_id: &str,
        origin: &str,
        permission: &str,
        cx: &mut Context<Self>,
    ) {
        self.controller
            .revoke_site_permission(profile_id, origin, permission);
        cx.notify();
    }

    pub(crate) fn handle_rail_drop(
        &mut self,
        item: &RailDragItem,
        target: shell::cef_engine::RailDropTarget,
        cx: &mut Context<Self>,
    ) {
        let result = match item {
            RailDragItem::Tab { tab_id, .. } => {
                self.controller.handle_rail_tab_drop(*tab_id, target)
            }
            RailDragItem::Pin { pin_id, .. } => {
                self.controller.handle_rail_pin_drop(*pin_id, target)
            }
        };
        if result.is_ok() {
            cx.notify();
        }
    }

    pub(crate) fn assign_active_workspace_profile(
        &mut self,
        profile_id: Option<omasium_core::ProfileId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.controller.assign_active_workspace_profile(profile_id) {
            Ok(label) => {
                self.show_toast(
                    format!("New tabs in this workspace will use profile \"{label}\""),
                    window,
                    cx,
                );
                cx.notify();
            }
            Err(err) => {
                self.show_toast(err, window, cx);
            }
        }
    }

    pub(crate) fn quick_create_isolated_profile(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing_names: Vec<String> = self
            .controller
            .profiles()
            .into_iter()
            .map(|p| p.name)
            .collect();
        let candidates = ["Work", "Studio", "Personal", "Dev", "Research"];
        let chosen = candidates
            .iter()
            .map(|s| (*s).to_owned())
            .find(|c| !existing_names.iter().any(|e| e.eq_ignore_ascii_case(c)))
            .unwrap_or_else(|| format!("Profile {}", existing_names.len() + 1));
        match self.controller.create_profile(&chosen) {
            Ok(pid) => {
                if self.controller.active_workspace_id().is_some() {
                    let _ = self.controller.assign_active_workspace_profile(Some(pid));
                    self.show_toast(
                        format!("Created & assigned isolated profile \"{chosen}\""),
                        window,
                        cx,
                    );
                } else {
                    self.show_toast(
                        format!(
                            "Created isolated profile \"{chosen}\" (assign in any named workspace)"
                        ),
                        window,
                        cx,
                    );
                }
                cx.notify();
            }
            Err(err) => self.show_toast(err, window, cx),
        }
    }

    pub(crate) fn toggle_rail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        let folded = self.controller.toggle_rail_folded();
        if !folded {
            self.chrome.ultra_narrow_active_side = UltraNarrowSide::LeftRail;
        }
        self.controller.save_session_snapshot();
        self.suspend_page_interaction(window, cx);
        cx.notify();
    }

    pub(crate) fn toggle_pin_active(&mut self, cx: &mut Context<Self>) {
        let _ = self.controller.toggle_pin_active();
        self.controller.save_session_snapshot();
        cx.notify();
    }

    pub(crate) fn toggle_bookmark_active(&mut self, cx: &mut Context<Self>) {
        let prev_bm_id = self.controller.active_bookmark_record().map(|b| b.id);
        let saved = self.controller.toggle_bookmark_active();
        let now_ms = self.now_wall_ms();
        if saved {
            if let Some(rec) = self.controller.active_bookmark_record() {
                self.sync_manager.record_bookmark_upsert(&rec, now_ms);
            }
        } else if let Some(id) = prev_bm_id {
            self.sync_manager
                .record_bookmark_delete(&id.to_string(), now_ms);
        }
        self.show_toast_bg(
            if saved {
                "Saved to Bookmarks"
            } else {
                "Removed from Bookmarks"
            },
            cx,
        );
        cx.notify();
    }

    pub(crate) fn set_archive_scope(&mut self, scope: ArchiveScope, cx: &mut Context<Self>) {
        self.chrome.archive_scope = scope;
        self.chrome.archive_selected = 0;
        self.chrome.archive_delete_confirm_id = None;
        self.chrome.archive_last_scrolled.set(None);
        cx.notify();
    }

    pub(crate) fn open_overlay(
        &mut self,
        kind: OverlayKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if kind == OverlayKind::Palette {
            self.open_palette_with_prefix("", window, cx);
            return;
        }
        if kind == OverlayKind::Archive {
            self.open_archive_at_scope(self.chrome.archive_scope, window, cx);
            return;
        }
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        if self.chrome.overlay == Some(kind) {
            self.dismiss_overlay(None, window, cx);
            return;
        }
        self.address_editing = false;
        if kind != OverlayKind::PasskeyModal {
            self.cancel_passkey_if_active();
        }
        self.chrome.workspace_dropdown_hovered = None;
        self.chrome.open_overlay(kind);
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_overlay(cx));
        if kind == OverlayKind::Settings {
            self.refresh_vault_summary_async(cx);
        }
        if kind == OverlayKind::TabOverview {
            self.chrome.overview_selected = 0;
            self.overview_filter_input.update(cx, |input, cx| {
                input.set_value(String::new(), window, cx);
                input.focus(window, cx);
            });
        } else if kind == OverlayKind::PasskeyModal {
            self.passkey_modal_focus.focus(window, cx);
        } else if kind == OverlayKind::VaultPicker {
            self.vault_modal_focus.focus(window, cx);
        } else if kind == OverlayKind::TrustModal {
            self.trust_modal_focus.focus(window, cx);
        } else if kind.is_decision_sheet() {
            self.dialog_close_focus.focus(window, cx);
        } else {
            self.focus.focus(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn dismiss_overlay(
        &mut self,
        button: Option<PointerButton>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chrome.palette_new_tab_mode = false;
        self.chrome.archive_delete_confirm_id = None;
        self.chrome.workspace_dropdown_hovered = None;
        self.chrome.creating_workspace = false;
        self.chrome.new_workspace_error = None;
        self.chrome.context_menu = None;
        let Some(previous) = self.chrome.overlay.take() else {
            return;
        };
        if previous == OverlayKind::PasskeyModal {
            let cmd = self
                .passkey_session
                .as_mut()
                .and_then(PasskeyModalSession::cancel_by_user);
            self.passkey_poll_task = None;
            self.passkey_session = None;
            if let Some(cmd) = cmd {
                self.send_host_command(cmd);
            }
            self.sync_broker_private_step();
        }
        if previous == OverlayKind::VaultPicker {
            self.vault_session = None;
        }
        if previous == OverlayKind::TrustModal {
            self.supervision.deny_active_modal();
            self.sync_broker_private_step();
        }
        if let (Some(btn), Some(view)) = (button, self.active_view_mut()) {
            view.suppress_pointer_until_release(btn);
        }
        if self.active_view().is_some() && !self.is_active_tab_in_reader() {
            if !self
                .page_input
                .update(cx, |p, cx| p.resume_from_overlay(window, cx))
            {
                self.focus_page(window, cx);
            }
        } else {
            self.focus_page(window, cx);
        }
        cx.notify();
    }

    fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.chrome.fullscreen = !self.chrome.fullscreen;
        self.chrome.fullscreen_bar_revealed = false;
        self.suspend_page_interaction(window, cx);
        if window.is_fullscreen() != self.chrome.fullscreen {
            window.toggle_fullscreen();
        }
        cx.notify();
    }

    fn details(&self, theme: &Theme, window: &Window, cx: &App) -> impl IntoElement + use<> {
        let viewport = window.viewport_size();
        let renderer = window.gpu_specs().map_or_else(
            || "Unavailable".to_string(),
            |gpu| {
                let backend = if gpu.is_software_emulated {
                    "Software"
                } else {
                    "GPU"
                };
                let mut name = gpu.device_name.as_str();
                if viewport.width < px(32. * theme.size)
                    && let Some((device, _)) = name.split_once(" (")
                {
                    name = device;
                }
                format!("{backend} · {name}")
            },
        );
        let gpu_surface = self.surface_registry.as_ref().map_or_else(
            || "Unavailable · no wgpu registry".to_string(),
            |registry| {
                let caps = to_consumer_capabilities(&registry.capabilities());
                if caps.supports_dmabuf_import() {
                    let count = caps
                        .supported_bgra8_modifiers
                        .iter()
                        .filter(|m| m.plane_count == 1 && m.sampled_importable)
                        .count();
                    let sync_note = if caps.has_external_semaphore_fd {
                        "sync-fd GPU wait"
                    } else {
                        "sync-fd via off-UI poll (wgpu-hal lacks VK_KHR_external_semaphore_fd)"
                    };
                    format!("DMA-BUF single-plane BGRA8 ({count} modifiers · {sync_note})")
                } else {
                    format!(
                        "Unavailable · {}",
                        caps.unavailable_reason()
                            .unwrap_or_else(|| "unsupported".into())
                    )
                }
            },
        );
        let hz = frame_rate_from_interval(window.refresh_interval(cx));
        let rows = [
            ("Engine", self.engine.clone().unwrap_or_default()),
            ("GPUI", renderer),
            ("GPU Surface", gpu_surface),
            (
                "Window",
                format!(
                    "{} × {} · {}× · {hz} Hz",
                    u32::from(viewport.width),
                    u32::from(viewport.height),
                    window.scale_factor()
                ),
            ),
            ("Typeface", format!("{} · {} px", theme.font, theme.size)),
            (
                "Config",
                self.config_manager
                    .active()
                    .loaded_from
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "Built-in defaults".into()),
            ),
        ];
        div()
            .flex()
            .flex_col()
            .gap(px(7.))
            .mt(px(18.))
            .children(rows.map(|(label, value)| {
                div()
                    .flex()
                    .gap(px(12.))
                    .child(
                        div()
                            .w(px(6. * theme.size))
                            .flex_none()
                            .text_color(rgb(theme.secondary))
                            .child(label),
                    )
                    .child(div().flex_1().min_w_0().child(value))
            }))
    }

    fn render_surface_test_viewport(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let layout = self.chrome_layout(window);
        let scale = window.scale_factor().max(1.0);
        let target_w = ((layout.page_bounds.width * scale).round() as u32).max(64);
        let target_h =
            (((layout.page_bounds.height - 34.0).max(64.0) * scale).round() as u32).max(64);

        let mut counters_text = String::from("No wgpu registry");
        let surface_registry = self.surface_registry.clone();
        if let Some(state) = &mut self.synthetic_surface {
            if let Some(registry) = surface_registry {
                let device_gen = registry.device_generation();
                if state.token.is_none()
                    || state.device_generation != device_gen
                    || state.size != (target_w, target_h)
                {
                    if let Some(old) = state.token.take() {
                        let _ = window.drop_image(old.image());
                    }
                    match create_synthetic_checkerboard_surface(
                        &registry,
                        target_w,
                        target_h,
                        (32.0 * scale).round().max(16.0) as u32,
                        [0.10, 0.45, 0.34, 1.0],
                        [0.16, 0.22, 0.32, 1.0],
                    ) {
                        Ok(token) => {
                            state.token = Some(token);
                            state.device_generation = device_gen;
                            state.size = (target_w, target_h);
                            state.error = None;
                            let counters = registry.counters();
                            eprintln!(
                                "omasium: surface-test · checkerboard {target_w}×{target_h} cpu_upload_bytes={}",
                                counters.cpu_upload_bytes
                            );
                        }
                        Err(err) => {
                            state.error = Some(err);
                        }
                    }
                }
                let counters = registry.counters();
                counters_text = format!(
                    "cpu_upload_bytes={} · frames_submitted={} · gpu_completions={}",
                    counters.cpu_upload_bytes, counters.frames_submitted, counters.gpu_completions
                );
            } else {
                state.error = Some("GPUI wgpu external surface registry unavailable".into());
            }
        }

        let state = self.synthetic_surface.as_ref().unwrap();
        let token_image = state.token.as_ref().map(GpuSurfaceToken::image);
        let overlay_visible = state.overlay_visible;
        let error = state.error.clone();

        let subbar = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .w_full()
            .h(px(34.))
            .px(px(12.))
            .border_b_1()
            .border_color(rgb(theme.border))
            .child(div().child("omasium://surface-test · Synthetic GPU Checkerboard"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .id("toggle-overlay")
                            .role(Role::Button)
                            .cursor_pointer()
                            .text_color(rgb(theme.accent))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(s) = &mut this.synthetic_surface {
                                    s.overlay_visible = !s.overlay_visible;
                                    cx.notify();
                                }
                            }))
                            .child(if overlay_visible {
                                "Hide overlay"
                            } else {
                                "Show overlay"
                            }),
                    )
                    .child(
                        div()
                            .id("back-start")
                            .role(Role::Button)
                            .cursor_pointer()
                            .text_color(rgb(theme.secondary))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.navigate_to(Page::Start, window, cx)
                            }))
                            .child("Start"),
                    ),
            );

        div()
            .id("surface-test-viewport")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .flex()
            .flex_col()
            .child(subbar)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .map(|area| {
                        if let Some(error) = error {
                            area.flex().items_center().justify_center().child(error)
                        } else {
                            area.child(
                                canvas(
                                    |_, _, _| (),
                                    move |bounds, _, window, _| {
                                        if let Some(image) = token_image {
                                            let _ = window.paint_image(
                                                bounds,
                                                bounds,
                                                Default::default(),
                                                image,
                                                0,
                                                false,
                                            );
                                        }
                                    },
                                )
                                .size_full(),
                            )
                        }
                    })
                    .when(overlay_visible, |area| {
                        area.child(
                            div()
                                .id("gpu-surface-overlay")
                                .absolute()
                                .top(px(36.))
                                .left(px(36.))
                                .p(px(16.))
                                .bg(rgb(theme.background))
                                .border_1()
                                .border_color(rgb(theme.accent))
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child("GPUI Overlay Above GPU Surface"),
                                )
                                .child(div().text_color(rgb(theme.secondary)).child(counters_text)),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_native_start_or_about(
        &self,
        page: &Page,
        theme: &Theme,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let font = theme.size;
        let compact = window.viewport_size().width < px(37. * font);
        let short = *page == Page::About && window.viewport_size().height < px(27. * font);
        let (target, link_label) = match page {
            Page::Start => (Page::About, "Window details"),
            Page::About => (Page::Start, "Start page"),
            _ => unreachable!(),
        };
        let is_private = self.controller.is_private_workspace_active();
        let recent = if is_private {
            Vec::new()
        } else {
            self.controller.recent_visits(6)
        };

        let prompt = div()
            .id("start-url-prompt")
            .role(Role::Button)
            .aria_label("Focus address bar")
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .w_full()
            .py(px(font * 0.85))
            .px(px(font))
            .rounded(px(6.))
            .bg(rgb(theme.field))
            .border_1()
            .border_color(rgb(theme.border))
            .cursor_text()
            .hover(|s| s.border_color(rgb(theme.accent)))
            .on_click(cx.listener(|this, _, window, cx| this.begin_address_edit(window, cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(div().text_color(rgb(theme.accent)).child("›"))
                    .child(
                        div()
                            .text_color(rgb(theme.secondary))
                            .child("Enter URL or search…"),
                    ),
            )
            .when(!compact, |bar| {
                bar.child(div().text_color(rgb(theme.secondary)).child("Ctrl L"))
            });

        let link =
            div()
                .id("page-link")
                .role(Role::Link)
                .aria_label(link_label)
                .focusable()
                .tab_stop(true)
                .focus_visible(|style| style.underline())
                .cursor_pointer()
                .text_color(rgb(theme.accent))
                .hover(|style| style.underline())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.navigate_to(target.clone(), window, cx)
                }))
                .child(link_label);

        let content = div()
            .w_full()
            .max_w(px(font * 42.))
            .flex()
            .flex_col()
            .flex_none()
            .when(!short, |content| content.child(heading(theme)))
            .child(prompt)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_between()
                    .gap_x(px(12.))
                    .gap_y(px(4.))
                    .mt(px(10.))
                    .child(div().text_color(rgb(theme.secondary)).child(
                        "Ctrl T new tab · Ctrl K palette · Ctrl Alt B panel · Ctrl Alt R reader",
                    ))
                    .child(link),
            )
            .when(engine::installed(), |content| {
                content.child(
                    div()
                        .id("journal")
                        .role(Role::Link)
                        .mt(px(12.))
                        .cursor_pointer()
                        .text_color(rgb(theme.accent))
                        .hover(|style| style.underline())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.navigate_to(Page::Web(Route::Journal), window, cx)
                        }))
                        .child("Read the journal →"),
                )
            })
            .when(*page == Page::Start && is_private, |content| {
                content.child(
                    div()
                        .w_full()
                        .mt(px(20.))
                        .p(px(14.))
                        .rounded(px(6.))
                        .bg(rgb(theme.field))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_start()
                        .gap(px(10.))
                        .child(
                            div()
                                .pt(px(2.))
                                .flex_none()
                                .child(icon_svg(Icon::PrivateMask, 16., theme.accent)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme.foreground))
                                        .child("Ephemeral Private Workspace"),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .text_size(px((font - 1.5).max(12.)))
                                        .text_color(rgb(theme.secondary))
                                        .child("Isolated in-memory Chromium profile. Visits, cookies, cache, and downloads are never saved to disk and are purged when you end this session or close the last private tab."),
                                ),
                        ),
                )
            })
            .when(*page == Page::Start && !is_private && !recent.is_empty(), |content| {
                content.child(
                    div()
                        .mt(px(20.))
                        .pt(px(12.))
                        .border_t_1()
                        .border_color(rgb(theme.border))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px((font - 1.5).max(11.)))
                                .text_color(rgb(theme.secondary))
                                .child("Recent"),
                        )
                        .children(
                            recent
                                .into_iter()
                                .enumerate()
                                .map(|(i, (url, title, host))| {
                                    let label = tab_display_label(&title, &url);
                                    div()
                                        .id(("start-recent", i))
                                        .role(Role::Link)
                                        .px(px(8.))
                                        .py(px(5.))
                                        .rounded(px(4.))
                                        .bg(rgb(theme.field))
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(10.))
                                        .hover(|s| s.bg(rgb(theme.selection)))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.navigate_to(
                                                Page::from_stored_url(&url),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(div().flex_1().min_w_0().truncate().child(label))
                                        .child(
                                            div()
                                                .flex_none()
                                                .text_size(px(11.))
                                                .text_color(rgb(theme.secondary))
                                                .child(host),
                                        )
                                }),
                        ),
                )
            })
            .when(*page == Page::About, |el| {
                el.child(self.details(theme, window, cx))
            });

        div()
            .id("native-page")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_y_scroll()
            .child(
                div()
                    .min_h_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .p(px(16.))
                    .child(content),
            )
            .into_any_element()
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_color_scheme_to_host(cx);
        let theme = cx.global::<Theme>().clone();
        let layout = self.chrome_layout(window);
        // Record settled presentation for 32 px dock/overlay hysteresis.
        self.right_panel
            .record_presentation(layout.right_panel_presentation);
        if self.right_panel.open
            && self.right_panel.active_surface == RightPanelSurface::Tab(PanelTab::Agent)
        {
            self.agent_tab.resize_for_pixels(
                layout.effective_right_panel_width,
                f32::from(window.viewport_size().height),
                theme.size,
            );
        }

        let active_page = self.controller.active_page();
        let rail_open = !self.controller.rail_folded();
        let viewport_size = window.viewport_size();
        let viewport_w = f32::from(viewport_size.width);
        let viewport_h = f32::from(viewport_size.height);

        let viewport_base = if self.chrome.overlay == Some(OverlayKind::Archive) {
            let archive_entries = self.archive_entries(cx);
            let archive_focused = self.archive_filter.focus_handle(cx).is_focused(window);
            render_archive_page(
                self,
                self.chrome.archive_scope,
                &archive_entries,
                self.chrome.archive_selected,
                &self.archive_filter,
                archive_focused,
                &self.chrome.archive_scroll,
                &self.chrome.archive_last_scrolled,
                self.chrome.archive_delete_confirm_id.as_deref(),
                &theme,
                cx,
            )
        } else if self.chrome.overlay == Some(OverlayKind::TabOverview) {
            let overview_query = self.overview_filter_input.read(cx).value().to_string();
            let sections = collect_overview_sections(
                self,
                &self.controller,
                &overview_query,
                self.chrome.overview_filter,
            );
            render_overview_page(
                &sections,
                self.chrome.overview_filter,
                self.chrome.overview_selected,
                &self.chrome.overview_cols,
                layout.page_bounds.width,
                &self.overview_filter_input,
                &theme,
                cx,
            )
        } else if self.chrome.overlay == Some(OverlayKind::Settings) {
            let snap = self.settings_snapshot();
            render_settings_page(
                self.chrome.settings_section,
                &snap,
                &self.chrome.settings_scroll,
                &theme,
                cx,
            )
            .into_any_element()
        } else if let Some(split) = self.controller.active_split() {
            self.render_split_viewport(split, layout.page_bounds, &theme, window, cx)
        } else if let Some(active_tid) = self.controller.active_tab_id() {
            self.render_tab_viewport(active_tid, true, &theme, window, cx)
        } else {
            match active_page {
                Page::SurfaceTest => self.render_surface_test_viewport(&theme, window, cx),
                Page::Start | Page::About => {
                    self.render_native_start_or_about(&active_page, &theme, window, cx)
                }
                Page::Web(_) => self.render_active_web_viewport(&theme, window, cx),
            }
        };

        let show_devtools_for_active = self.chrome.overlay.is_none()
            && self
                .devtools_drawer
                .is_some_and(|d| self.controller.active_view_id() == Some(d.target_view_id));
        let main_plus_devtools =
            if show_devtools_for_active && let Some(dt_state) = self.devtools_drawer {
                self.render_with_devtools_drawer(
                    viewport_base,
                    dt_state,
                    layout.page_bounds,
                    &theme,
                    cx,
                )
            } else {
                viewport_base
            };

        let active_before_unload = self.controller.active_view_id().and_then(|vid| {
            self.pending_before_unload
                .filter(|(pending_vid, _)| *pending_vid == vid)
        });
        let active_permission_prompt = self.controller.active_view_id().and_then(|vid| {
            self.pending_permissions
                .iter()
                .find(|p| p.view_id == vid)
                .cloned()
        });
        let active_connected_session = self
            .controller
            .active_tab_id()
            .and_then(|tid| self.supervision.session_for_tab(tid))
            .cloned();
        let viewport_content = div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .flex()
            .flex_col()
            .when_some(active_connected_session, |wrap, sess| {
                wrap.child(render_connected_tab_banner(&sess, &theme, cx))
            })
            .when_some(active_before_unload, |wrap, (vid, is_reload)| {
                let leave_label = if is_reload {
                    "Reload page"
                } else {
                    "Leave page"
                };
                let hover_bg = theme.wash;
                let danger = theme.danger;
                wrap.child(
                    div()
                        .id("before-unload-banner")
                        .w_full()
                        .px(px(14.))
                        .py(px(8.))
                        .bg(rgb(theme.field))
                        .border_b_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .text_size(px(theme.text_ui()))
                                .text_color(rgb(theme.foreground))
                                .child("This page has unsaved changes."),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .id("before-unload-stay")
                                        .role(Role::Button)
                                        .cursor_pointer()
                                        .px(px(10.))
                                        .py(px(4.))
                                        .rounded(px(5.))
                                        .border_1()
                                        .border_color(rgb(theme.hairline))
                                        .text_size(px(theme.text_meta()))
                                        .text_color(rgb(theme.foreground))
                                        .hover(move |s| s.bg(rgb(hover_bg)))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.resolve_before_unload(vid, false, window, cx);
                                        }))
                                        .child("Stay"),
                                )
                                .child(
                                    div()
                                        .id("before-unload-leave")
                                        .role(Role::Button)
                                        .cursor_pointer()
                                        .px(px(10.))
                                        .py(px(4.))
                                        .rounded(px(5.))
                                        .bg(rgb(danger))
                                        .text_size(px(theme.text_meta()))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(0xffffff))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.resolve_before_unload(vid, true, window, cx);
                                        }))
                                        .child(leave_label),
                                ),
                        ),
                )
            })
            .child(main_plus_devtools)
            .when(self.find_bar.open, |wrap| {
                wrap.child(render_find_bar(
                    &self.find_bar,
                    &self.find_input,
                    &theme,
                    cx,
                ))
            })
            .when_some(active_permission_prompt, |wrap, prompt| {
                wrap.child(render_permission_prompt_card(&prompt, &theme, cx))
            })
            .into_any_element();

        let overlay_right_panel_info = if matches!(
            layout.right_panel_presentation,
            PanelPresentation::Overlay | PanelPresentation::Maximized
        ) {
            Some(self.active_right_panel_info(cx))
        } else {
            None
        };

        let minimal_chrome = self.window_mode.is_minimal_chrome();
        let workspace = div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_row()
            .when(
                !minimal_chrome && layout.rail_presentation == PanelPresentation::Docked,
                |row| {
                    row.child(
                        self.left_rail_view.clone().cached(
                            StyleRefinement::default()
                                .w(px(RAIL_WIDTH))
                                .h_full()
                                .flex_none(),
                        ),
                    )
                },
            )
            .child(viewport_content)
            .when(
                !minimal_chrome && layout.right_panel_presentation == PanelPresentation::Docked,
                |row| {
                    row.child(
                        self.right_panel_view.clone().cached(
                            StyleRefinement::default()
                                .w(px(layout.effective_right_panel_width))
                                .h_full()
                                .flex_none(),
                        ),
                    )
                },
            )
            // Narrow-tile overlay panels & Maximized panel (0 px CEF page reflow).
            .when(
                layout.rail_presentation == PanelPresentation::Overlay,
                |row| {
                    row.child(render_left_rail(
                        self,
                        &self.controller,
                        PanelPresentation::Overlay,
                        self.chrome.workspace_switcher_placement,
                        &self.rail_focus,
                        self.held_ctrl.is_visible(),
                        self.chrome.overlay,
                        self.chrome.rail_folder_prompt.as_ref(),
                        self.chrome.rail_folder_error.as_deref(),
                        &self.rail_folder_input,
                        &theme,
                        cx,
                    ))
                },
            )
            .when(
                matches!(
                    layout.right_panel_presentation,
                    PanelPresentation::Overlay | PanelPresentation::Maximized
                ),
                |row| {
                    row.child(render_right_panel(
                        self,
                        overlay_right_panel_info.expect("overlay panel info built"),
                        &self.right_panel,
                        layout.right_panel_presentation,
                        layout.effective_right_panel_width,
                        &self.right_panel_focus,
                        &self.note_textarea,
                        &self.read_filter,
                        &self.saved_filter,
                        &self.bookmark_folder_input,
                        &self.history_filter,
                        &self.downloads_filter,
                        &self.zap_selector_input,
                        &self.extension_path_input,
                        &self.agent_tab,
                        &self.agent_focus,
                        &theme,
                        cx,
                    ))
                },
            );

        let palette_query = self.palette_input.read(cx).value().to_string();
        let palette_items = if self.chrome.overlay == Some(OverlayKind::Palette) {
            self.palette_items(cx)
        } else {
            Vec::new()
        };
        let modal_overlay = self
            .chrome
            .overlay
            .filter(|kind| !kind.is_full_viewport_page());
        let toast_message = self.chrome.toast_message.clone();

        div()
            .id("omasium-shell")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .key_context("Browser")
            .font_family(theme.font.clone())
            .text_size(px(theme.size.max(13.)))
            .text_color(rgb(theme.foreground))
            .bg(rgb(theme.background))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if let Some((start_x, start_width)) = this.right_panel.resize_drag {
                    let delta = start_x - f32::from(event.position.x);
                    this.right_panel.set_width(start_width + delta);
                    cx.notify();
                } else {
                    let _ = this.update_split_divider_drag(event.position, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, window, cx| {
                    this.finish_right_panel_resize(window, cx);
                    this.finish_split_divider_drag(window, cx);
                }),
            )
            .on_modifiers_changed(cx.listener(Self::handle_modifiers_changed))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = &event.keystroke;
                // Reader Mode `[` / `]` font size adjustment when no text input or overlay is active.
                if this.chrome.overlay.is_none()
                    && this.is_active_tab_in_reader()
                    && !this.editing(window, cx)
                    && !this.is_right_panel_text_focused(window, cx)
                    && key.modifiers == Modifiers::default()
                {
                    if key.key == "[" || key.key_char.as_deref() == Some("[") {
                        this.adjust_reader_font_size(-1.0, cx);
                        cx.stop_propagation();
                        return;
                    }
                    if key.key == "]" || key.key_char.as_deref() == Some("]") {
                        this.adjust_reader_font_size(1.0, cx);
                        cx.stop_propagation();
                        return;
                    }
                }
                let Some(kind) = this.chrome.overlay else {
                    return;
                };
                if kind == OverlayKind::PasskeyModal {
                    if this.handle_passkey_modal_key_down(event, window, cx) {
                        cx.stop_propagation();
                    }
                    return;
                }
                if kind == OverlayKind::Settings && key.key == "tab" {
                    let reverse = key.modifiers.shift;
                    let next = this.chrome.settings_section.step(reverse);
                    this.select_settings_section(next, cx);
                    cx.stop_propagation();
                    return;
                }
                if key.modifiers != Modifiers::default() {
                    return;
                }
                match key.key.as_str() {
                    "up" | "down" if kind == OverlayKind::Palette => {
                        this.step_palette_selection(key.key == "up", cx);
                    }
                    "enter" if kind == OverlayKind::Palette => {
                        let items = this.palette_items(cx);
                        if let Some(item) = items.get(this.chrome.palette_selected).cloned() {
                            this.execute_palette_action(item.action, None, window, cx);
                        }
                    }
                    "up" | "down" if kind == OverlayKind::ContextMenu => {
                        this.step_context_menu(key.key == "up", cx);
                    }
                    "enter" if kind == OverlayKind::ContextMenu => {
                        this.activate_selected_context_menu_item(window, cx);
                    }
                    "enter" if kind == OverlayKind::Dialog => {
                        this.dismiss_overlay(None, window, cx);
                    }
                    "enter" if kind == OverlayKind::TrustModal => {
                        this.approve_trust_modal(window, cx);
                    }
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .on_action(cx.listener(Self::focus_address))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(|this, _: &Quit, window, cx| this.quit_window(window, cx)))
            .on_action(cx.listener(|this, _: &NewTab, window, cx| {
                this.open_command_palette(true, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &CloseTab, window, cx| this.close_active_tab(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ReopenTab, window, cx| this.reopen_closed_tab(window, cx)),
            )
            .on_action(cx.listener(|this, _: &Back, window, cx| this.navigate_back(window, cx)))
            .on_action(
                cx.listener(|this, _: &Forward, window, cx| this.navigate_forward(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &Reload, window, cx| this.reload_active_tab(window, cx)),
            )
            .on_action(cx.listener(|this, _: &PageTab, window, cx| this.tab(false, window, cx)))
            .on_action(cx.listener(|this, _: &PageBackTab, window, cx| this.tab(true, window, cx)))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| {
                if this.is_active_tab_in_reader() {
                    this.adjust_reader_font_size(1.0, cx);
                } else {
                    this.zoom_and_persist(Some(0.5), cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| {
                if this.is_active_tab_in_reader() {
                    this.adjust_reader_font_size(-1.0, cx);
                } else {
                    this.zoom_and_persist(Some(-0.5), cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ZoomReset, _, cx| {
                this.zoom_and_persist(None, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleDevTools, window, cx| {
                this.toggle_devtools(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FindInPage, window, cx| {
                this.open_find_in_page(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FindNext, _, cx| {
                if this.find_bar.open {
                    this.step_find_in_page(true, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FindPrev, _, cx| {
                if this.find_bar.open {
                    this.step_find_in_page(false, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ViewSource, window, cx| {
                this.open_active_view_source(window, cx);
            }))
            .on_action(cx.listener(|this, _: &PrintPage, window, cx| {
                this.print_active_page_to_pdf(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleRail, window, cx| this.toggle_rail(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleRightPanel, window, cx| {
                this.toggle_right_panel(window, cx)
            }))
            .on_action(cx.listener(|this, _: &MaximizeRightPanel, window, cx| {
                this.toggle_right_panel_maximize(window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenNoteTab, window, cx| {
                this.open_or_toggle_note_tab(window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenAgentTab, window, cx| {
                this.open_right_panel_tab(PanelTab::Agent, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenReadTab, window, cx| {
                this.open_right_panel_tab(PanelTab::Read, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SaveToReadingList, window, cx| {
                this.save_active_to_reading_list(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleReaderMode, window, cx| {
                this.toggle_reader_mode(window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleReaderView, window, cx| {
                this.toggle_reader_view_mode(window, cx)
            }))
            .on_action(cx.listener(|this, _: &CopyMarkdown, _, cx| this.copy_active_markdown(cx)))
            .on_action(cx.listener(|this, _: &CopyAddress, _, cx| this.copy_active_address(cx)))
            .on_action(cx.listener(|this, _: &ToggleArchive, window, cx| {
                this.open_archive_at_scope(ArchiveScope::Visited, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleDownloadsArchive, window, cx| {
                this.open_archive_at_scope(ArchiveScope::Downloads, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ToggleWorkspaceDropdown, window, cx| {
                    this.open_overlay(OverlayKind::WorkspaceDropdown, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ToggleTabOverview, window, cx| {
                this.open_overlay(OverlayKind::TabOverview, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleSettings, window, cx| {
                this.open_overlay(OverlayKind::Settings, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleShortcutGuide, window, cx| {
                this.open_overlay(OverlayKind::ShortcutGuide, window, cx)
            }))
            .on_action(cx.listener(|this, _: &TogglePalette, window, cx| {
                if this.chrome.overlay.is_none()
                    && !this.editing(window, cx)
                    && !this.is_right_panel_text_focused(window, cx)
                    && this.active_view().is_some()
                    && !this.is_active_tab_in_reader()
                    && this.is_ctrl_k_passthrough_active()
                {
                    cx.propagate();
                    return;
                }
                this.open_command_palette(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &TogglePaletteCommands, window, cx| {
                this.open_palette_with_prefix("> ", window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleDialog, window, cx| {
                this.open_overlay(OverlayKind::Dialog, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ToggleBookmark, _, cx| this.toggle_bookmark_active(cx)),
            )
            .on_action(
                cx.listener(|this, _: &ToggleTabMute, _, cx| this.toggle_active_tab_mute(cx)),
            )
            .on_action(cx.listener(|this, _: &ToggleFullscreen, window, cx| {
                this.toggle_fullscreen(window, cx)
            }))
            .on_action(cx.listener(|this, _: &CycleFocusForward, window, cx| {
                this.cycle_focus(false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &CycleFocusBackward, window, cx| {
                this.cycle_focus(true, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &PrevTab, window, cx| this.step_rail_tab(false, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &NextTab, window, cx| this.step_rail_tab(true, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &MruNextTab, window, cx| this.step_mru(true, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &MruPrevTab, window, cx| this.step_mru(false, window, cx)),
            )
            .on_action(cx.listener(|this, _: &SelectTab1, window, cx| {
                this.activate_rail_slot(1, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab2, window, cx| {
                this.activate_rail_slot(2, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab3, window, cx| {
                this.activate_rail_slot(3, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab4, window, cx| {
                this.activate_rail_slot(4, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab5, window, cx| {
                this.activate_rail_slot(5, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab6, window, cx| {
                this.activate_rail_slot(6, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab7, window, cx| {
                this.activate_rail_slot(7, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab8, window, cx| {
                this.activate_rail_slot(8, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectTab9, window, cx| {
                this.activate_rail_slot(9, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWorkspace1, window, cx| {
                this.switch_workspace(0, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWorkspace2, window, cx| {
                this.switch_workspace(1, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWorkspace3, window, cx| {
                this.switch_workspace(2, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWorkspace4, window, cx| {
                this.switch_workspace(3, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWorkspace5, window, cx| {
                this.switch_workspace(4, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWorkspace6, window, cx| {
                this.switch_workspace(5, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWorkspace7, window, cx| {
                this.switch_workspace(6, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWorkspace8, window, cx| {
                this.switch_workspace(7, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SelectWorkspace9, window, cx| {
                this.switch_workspace(8, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenPrivateWorkspace, window, cx| {
                this.open_private_workspace(None, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenVaultPicker, window, cx| {
                this.open_vault_picker(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &NewWindow, _, cx| this.open_new_browser_window(None, cx)),
            )
            .on_action(cx.listener(|this, _: &OpenPeek, _, cx| this.open_peek_window(None, cx)))
            .on_action(cx.listener(|this, _: &PromotePeek, window, cx| {
                this.promote_peek_to_main(window, cx)
            }))
            .on_action(cx.listener(|this, _: &TogglePip, _, cx| this.open_pip_window(None, cx)))
            .when(self.window_mode == WindowMode::Peek, |root| {
                let committed_url = self.committed_address().to_owned();
                let nav_state = self.active_topbar_nav_state();
                let page_title = self
                    .active_view()
                    .map(|v| v.title.clone())
                    .filter(|t| !t.is_empty())
                    .or_else(|| self.controller.active_tab().map(|t| t.title.clone()))
                    .unwrap_or_default();
                root.child(render_peek_bar(
                    &committed_url,
                    &page_title,
                    nav_state.can_go_back,
                    nav_state.can_go_forward,
                    &theme,
                    cx,
                ))
            })
            .when(self.window_mode == WindowMode::Pip, |root| {
                let page_title = self
                    .active_view()
                    .map(|v| v.title.clone())
                    .filter(|t| !t.is_empty())
                    .or_else(|| self.controller.active_tab().map(|t| t.title.clone()))
                    .unwrap_or_default();
                root.child(render_pip_bar(&page_title, &theme, cx))
            })
            .when(
                self.window_mode == WindowMode::Browser && layout.top_bar_visible,
                |root| {
                    root.child(
                        self.topbar_view.clone().cached(
                            StyleRefinement::default()
                                .w_full()
                                .h(px(TOP_BAR_HEIGHT))
                                .flex_none(),
                        ),
                    )
                },
            )
            .child(workspace)
            .when_some(
                self.chrome
                    .switcher_visible
                    .then(|| render_mru_switcher(self, &self.controller, &theme))
                    .flatten(),
                |root, mru| root.child(mru),
            )
            .when_some(modal_overlay, |root, kind| {
                let committed_url = self.committed_address().to_owned();
                let (doc_id, a11y_nodes) = self.active_a11y_snapshot();
                root.child(render_overlay(
                    self,
                    kind,
                    &self.chrome,
                    &self.controller,
                    rail_open,
                    viewport_w,
                    viewport_h,
                    &palette_query,
                    &palette_items,
                    &self.palette_input,
                    &self.new_workspace_input,
                    &committed_url,
                    doc_id,
                    a11y_nodes,
                    &self.dialog_close_focus,
                    &theme,
                    cx,
                ))
            })
            .when_some(toast_message, |root, msg| {
                root.child(
                    div()
                        .id("shell-status-toast")
                        .absolute()
                        .bottom(px(16.))
                        .right(px(16.))
                        .px(px(12.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(rgb(theme.field))
                        .border_1()
                        .border_color(rgb(theme.accent))
                        .text_size(px(11.5))
                        .text_color(rgb(theme.foreground))
                        .child(msg),
                )
            })
            .into_any_element()
    }
}

fn format_date_prefix(wall_ms: u64) -> String {
    // Simple UTC YYYY-MM-DD derived from epoch days (zero chrono dependency).
    let days = (wall_ms / 86_400_000) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

fn heading(theme: &Theme) -> impl IntoElement + use<> {
    div()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(11.))
        .mb(px(24.))
        .child(emblem(theme))
        .child(
            div()
                .text_size(px(theme.size * 2.4))
                .font_weight(FontWeight::SEMIBOLD)
                .child("omasium"),
        )
}

fn emblem(theme: &Theme) -> impl IntoElement + use<> {
    let edge = theme.size * 2.6;
    div()
        .size(px(edge))
        .rounded_full()
        .border_color(rgb(theme.accent))
        .border(px(edge * 0.12))
        .flex()
        .justify_center()
        .items_center()
        .child(
            div()
                .size(px(edge * 0.32))
                .rounded_full()
                .bg(rgb(theme.sun)),
        )
}

fn run_check_frames(raw_args: Vec<std::ffi::OsString>) -> i32 {
    let mut args = Vec::with_capacity(raw_args.len());
    for arg in raw_args {
        let Some(text) = arg.to_str() else {
            eprintln!("omasium: --check-frames arguments must be valid UTF-8");
            return 2;
        };
        args.push(text.to_owned());
    }

    let opts = match CheckFramesOptions::parse(&args) {
        Ok(opts) => opts,
        Err(error) => {
            eprintln!("omasium: {error}\n\n{CHECK_FRAMES_USAGE}");
            return 2;
        }
    };
    if opts.help {
        println!("{CHECK_FRAMES_USAGE}");
        return 0;
    }

    if !engine::installed() {
        eprintln!("omasium: build the engine helper with `cargo build --locked --features cef`");
        return 1;
    }

    let env_info = adapter::host_environment();
    let initial_adapter = adapter::probe_vulkan(&[]);
    let accelerated_skip_reason = if !env_info.wayland_display_present {
        Some(
            "no Wayland display (offscreen helper runs with --ozone-platform=headless --disable-gpu)"
                .to_owned(),
        )
    } else if !initial_adapter.has_hardware_gpu() {
        let detail = initial_adapter
            .reason
            .as_deref()
            .unwrap_or("no hardware Vulkan adapter accessible");
        Some(format!("no hardware GPU access ({detail})"))
    } else {
        None
    };

    let mut engine_banner = None;
    let mut raw_cases = Vec::new();
    let mut modifier_targets: Vec<(&'static str, u64)> = Vec::new();

    for request in opts.requests() {
        if request.mode == FrameMode::Accelerated
            && let Some(reason) = &accelerated_skip_reason
        {
            raw_cases.push((request, None, Some(reason.clone())));
            continue;
        }
        match engine::run_frame_case(&request) {
            Ok((obs, banner)) => {
                if engine_banner.is_none() {
                    engine_banner = banner;
                }
                if let Some(frame) = &obs.frame
                    && let Some(hex) = frame.modifier.as_deref()
                    && let Some(modifier) = parse_modifier(hex)
                    && let Some(format) = cef_to_vk_format_name(&frame.format)
                {
                    modifier_targets.push((format, modifier));
                }
                raw_cases.push((request, Some(obs), None));
            }
            Err(error) => {
                eprintln!("omasium: {error}");
                return 1;
            }
        }
    }

    if engine_banner.is_none() {
        let ver = engine::version();
        if ver.starts_with("Chromium ") {
            engine_banner = Some(ver);
        }
    }

    let final_adapter = if modifier_targets.is_empty() {
        initial_adapter
    } else {
        adapter::probe_vulkan(&modifier_targets)
    };

    let cases = raw_cases
        .into_iter()
        .map(|(request, obs, skip)| match (obs, skip) {
            (Some(obs), _) => evaluate_case(request, obs, &final_adapter),
            (None, Some(reason)) => skipped_case(request, reason),
            (None, None) => unreachable!(),
        })
        .collect();

    let report = build_report(
        engine_banner,
        ReportInputs::current(),
        env_info,
        final_adapter,
        cases,
    );

    let json = match serde_json::to_string_pretty(&report) {
        Ok(json) => json,
        Err(error) => {
            eprintln!("omasium: failed to serialize frame diagnostics: {error}");
            return 1;
        }
    };

    let saved_path = if let Some(path) = &opts.output {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            eprintln!(
                "omasium: failed to create output directory {}: {error}",
                parent.display()
            );
            return 1;
        }
        if let Err(error) = std::fs::write(path, format!("{json}\n")) {
            eprintln!("omasium: failed to write {}: {error}", path.display());
            return 1;
        }
        Some(path.display().to_string())
    } else {
        None
    };

    if opts.json_stdout {
        println!("{json}");
    } else {
        print!("{}", format_summary(&report, saved_path.as_deref()));
    }

    i32::from(report.summary.assertion_counts.fail > 0)
}

fn parse_render_preference_env() -> RenderPreference {
    match std::env::var("OMASIUM_RENDER_MODE").ok().as_deref() {
        Some("accelerated") => RenderPreference::Accelerated,
        Some("software") => RenderPreference::Software,
        _ => RenderPreference::Auto,
    }
}

fn main() {
    let usage = "Usage: omasium [--software | --accelerated] [URL | omasium://journal/ | omasium://draft/ | omasium://geometry/ | omasium://controls/ | omasium://start | omasium://about | omasium://surface-test | --check-engine | --check-fixture | --check-frames | --check-surface]";
    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if raw_args.first().map(|a| a.as_os_str()) == Some(std::ffi::OsStr::new("--check-frames")) {
        std::process::exit(run_check_frames(raw_args[1..].to_vec()));
    }
    let mut render_preference = parse_render_preference_env();
    let mut window_mode = WindowMode::Browser;
    let mut preview_passkey: Option<PasskeyPreviewStage> =
        std::env::var("OMASIUM_PREVIEW_PASSKEY").ok().and_then(|v| {
            let trimmed = v.trim();
            if trimmed.is_empty() || trimmed == "0" || trimmed.eq_ignore_ascii_case("false") {
                None
            } else if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") {
                Some(PasskeyPreviewStage::ChoosingTransport)
            } else {
                PasskeyPreviewStage::parse(trimmed)
            }
        });
    let mut positional = Vec::new();
    for arg in raw_args {
        if arg == "--help" || arg == "-h" {
            println!("{usage}");
            return;
        } else if arg == "--accelerated" {
            render_preference = RenderPreference::Accelerated;
        } else if arg == "--software" {
            render_preference = RenderPreference::Software;
        } else if arg == "--peek" {
            window_mode = WindowMode::Peek;
        } else if arg == "--pip" {
            window_mode = WindowMode::Pip;
        } else if arg == "--preview-passkey" {
            preview_passkey = Some(PasskeyPreviewStage::ChoosingTransport);
        } else if let Some(raw_stage) = arg
            .to_str()
            .and_then(|s| s.strip_prefix("--preview-passkey="))
        {
            match PasskeyPreviewStage::parse(raw_stage) {
                Some(stage) => preview_passkey = Some(stage),
                None => {
                    eprintln!(
                        "omasium: unknown --preview-passkey stage '{raw_stage}' (expected qr|connecting|confirm|touch|pin|accounts|failed)"
                    );
                    std::process::exit(2);
                }
            }
        } else {
            positional.push(arg);
        }
    }
    let (pages, allow_restore) = match positional.as_slice() {
        [] if engine::installed() => (vec![Page::Web(Route::Journal)], preview_passkey.is_none()),
        [] => (vec![Page::Start], preview_passkey.is_none()),
        [arg] if arg == "--check-engine" || arg == "--check-fixture" => {
            if let Err(error) = engine::check(arg == "--check-fixture") {
                eprintln!("omasium: {error}");
                std::process::exit(1);
            }
            return;
        }
        [arg] if arg == "--check-surface" => {
            match omasium::surface_check::run_synthetic_checkerboard_check() {
                Ok(report) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).unwrap_or_default()
                    );
                    return;
                }
                Err(error) => {
                    eprintln!("omasium: surface check failed: {error}");
                    std::process::exit(1);
                }
            }
        }
        [address] => {
            let Some(page) = address
                .to_str()
                .filter(|s| !s.starts_with('-'))
                .and_then(Page::resolve)
            else {
                eprintln!("{usage}");
                std::process::exit(2);
            };
            (vec![page], false)
        }
        many => {
            // Desktop `%U` multi-URL launch: every argument must be an explicit
            // `http(s)://` or `omasium://` URI (reject stray bare words or flags).
            let mut resolved = Vec::with_capacity(many.len());
            for raw in many {
                let Some(page) = raw
                    .to_str()
                    .filter(|s| {
                        !s.starts_with('-')
                            && (s.starts_with("http://")
                                || s.starts_with("https://")
                                || s.starts_with("omasium://"))
                    })
                    .and_then(Page::resolve)
                else {
                    eprintln!("{usage}");
                    std::process::exit(2);
                };
                resolved.push(page);
            }
            (resolved, false)
        }
    };
    if !positional.is_empty() && window_mode == WindowMode::Browser && preview_passkey.is_none() {
        let forward_urls: Vec<String> = pages.iter().map(|p| p.address().to_owned()).collect();
        let sock = shell::broker_bridge::resolve_broker_socket_path();
        if shell::broker_bridge::try_forward_urls_to_running_instance(&sock, &forward_urls) {
            return;
        }
    }
    let mut pages_iter = pages.into_iter();
    let Some(page) = pages_iter.next() else {
        eprintln!("{usage}");
        std::process::exit(2);
    };
    let extra_pages: Vec<Page> = pages_iter.collect();
    gpui_platform::application()
        .with_assets(shell::icons::OmasiumAssets)
        .run(move |cx: &mut App| {
            if cx.graphical_environment().is_none() {
                eprintln!("omasium: open the window from a Wayland session");
                std::process::exit(1);
            }
            gpui_base::init(cx);
            theme::init(cx);
            // Note: `ctrl-space` is deliberately left unbound for Wayland IME (Mozc).
            cx.bind_keys([
                KeyBinding::new("ctrl-l", FocusAddress, None),
                KeyBinding::new("ctrl-t", NewTab, None),
                KeyBinding::new("ctrl-w", CloseTab, None),
                KeyBinding::new("ctrl-shift-t", ReopenTab, None),
                KeyBinding::new("ctrl-q", Quit, None),
                KeyBinding::new("escape", Cancel, None),
                KeyBinding::new("alt-left", Back, Some("Browser")),
                KeyBinding::new("alt-right", Forward, Some("Browser")),
                KeyBinding::new("tab", PageTab, Some("Browser")),
                KeyBinding::new("shift-tab", PageBackTab, Some("Browser")),
                KeyBinding::new("ctrl-r", Reload, Some("Browser")),
                KeyBinding::new("f5", Reload, Some("Browser")),
                KeyBinding::new("f6", CycleFocusForward, Some("Browser")),
                KeyBinding::new("shift-f6", CycleFocusBackward, Some("Browser")),
                KeyBinding::new("ctrl-=", ZoomIn, Some("Browser")),
                KeyBinding::new("ctrl-+", ZoomIn, Some("Browser")),
                KeyBinding::new("ctrl--", ZoomOut, Some("Browser")),
                KeyBinding::new("ctrl-0", ZoomReset, Some("Browser")),
                KeyBinding::new("ctrl-shift-b", ToggleRail, Some("Browser")),
                KeyBinding::new("ctrl-b", ToggleRail, Some("Browser")),
                KeyBinding::new("ctrl-alt-b", ToggleRightPanel, None),
                KeyBinding::new("ctrl-shift-.", ToggleRightPanel, None),
                KeyBinding::new("ctrl-shift->", ToggleRightPanel, None),
                KeyBinding::new("f12", ToggleDevTools, None),
                KeyBinding::new("ctrl-shift-i", ToggleDevTools, None),
                KeyBinding::new("ctrl-f", FindInPage, None),
                KeyBinding::new("f3", FindNext, None),
                KeyBinding::new("shift-f3", FindPrev, None),
                KeyBinding::new("ctrl-u", ViewSource, Some("Browser")),
                KeyBinding::new("ctrl-p", PrintPage, Some("Browser")),
                KeyBinding::new("ctrl-alt-e", MaximizeRightPanel, None),
                KeyBinding::new("ctrl-alt-n", OpenNoteTab, Some("Browser")),
                KeyBinding::new("ctrl-alt-a", OpenAgentTab, Some("Browser")),
                KeyBinding::new("ctrl-shift-l", OpenReadTab, Some("Browser")),
                KeyBinding::new("ctrl-alt-d", SaveToReadingList, Some("Browser")),
                KeyBinding::new("ctrl-alt-r", ToggleReaderMode, None),
                KeyBinding::new("ctrl-alt-m", ToggleReaderView, Some("Browser")),
                KeyBinding::new("ctrl-shift-m", CopyMarkdown, Some("Browser")),
                KeyBinding::new("ctrl-shift-c", CopyAddress, Some("Browser")),
                KeyBinding::new("ctrl-h", ToggleArchive, Some("Browser")),
                KeyBinding::new("ctrl-j", ToggleDownloadsArchive, Some("Browser")),
                KeyBinding::new("ctrl-shift-j", ToggleWorkspaceDropdown, Some("Browser")),
                KeyBinding::new("ctrl-shift-n", OpenPrivateWorkspace, Some("Browser")),
                KeyBinding::new("ctrl-shift-\\", OpenVaultPicker, Some("Browser")),
                KeyBinding::new("ctrl-shift-|", OpenVaultPicker, Some("Browser")),
                KeyBinding::new("ctrl-shift-a", ToggleTabOverview, Some("Browser")),
                KeyBinding::new("ctrl-,", ToggleSettings, None),
                KeyBinding::new("ctrl-shift-/", ToggleShortcutGuide, None),
                KeyBinding::new("ctrl-?", ToggleShortcutGuide, None),
                KeyBinding::new("ctrl-k", TogglePalette, Some("Browser")),
                KeyBinding::new("ctrl-shift-p", TogglePaletteCommands, Some("Browser")),
                KeyBinding::new("ctrl-shift-d", ToggleDialog, Some("Browser")),
                KeyBinding::new("ctrl-d", ToggleBookmark, Some("Browser")),
                KeyBinding::new("alt-shift-m", ToggleTabMute, Some("Browser")),
                KeyBinding::new("f11", ToggleFullscreen, Some("Browser")),
                KeyBinding::new("ctrl-pageup", PrevTab, Some("Browser")),
                KeyBinding::new("ctrl-pagedown", NextTab, Some("Browser")),
                KeyBinding::new("ctrl-tab", MruNextTab, Some("Browser")),
                KeyBinding::new("ctrl-shift-tab", MruPrevTab, Some("Browser")),
                KeyBinding::new("ctrl-1", SelectTab1, Some("Browser")),
                KeyBinding::new("ctrl-2", SelectTab2, Some("Browser")),
                KeyBinding::new("ctrl-3", SelectTab3, Some("Browser")),
                KeyBinding::new("ctrl-4", SelectTab4, Some("Browser")),
                KeyBinding::new("ctrl-5", SelectTab5, Some("Browser")),
                KeyBinding::new("ctrl-6", SelectTab6, Some("Browser")),
                KeyBinding::new("ctrl-7", SelectTab7, Some("Browser")),
                KeyBinding::new("ctrl-8", SelectTab8, Some("Browser")),
                KeyBinding::new("ctrl-9", SelectTab9, Some("Browser")),
                KeyBinding::new("alt-1", SelectWorkspace1, Some("Browser")),
                KeyBinding::new("alt-2", SelectWorkspace2, Some("Browser")),
                KeyBinding::new("alt-3", SelectWorkspace3, Some("Browser")),
                KeyBinding::new("alt-4", SelectWorkspace4, Some("Browser")),
                KeyBinding::new("alt-5", SelectWorkspace5, Some("Browser")),
                KeyBinding::new("alt-6", SelectWorkspace6, Some("Browser")),
                KeyBinding::new("alt-7", SelectWorkspace7, Some("Browser")),
                KeyBinding::new("alt-8", SelectWorkspace8, Some("Browser")),
                KeyBinding::new("alt-9", SelectWorkspace9, Some("Browser")),
                KeyBinding::new("ctrl-n", NewWindow, Some("Browser")),
                KeyBinding::new("ctrl-alt-o", OpenPeek, Some("Browser")),
                KeyBinding::new("ctrl-o", PromotePeek, Some("Browser")),
                KeyBinding::new("ctrl-alt-p", TogglePip, Some("Browser")),
            ]);
            page_input::bind_page_keys(cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            if window_mode == WindowMode::Browser {
                ensure_app_broker_started(cx);
            }
            open_omasium_window(
                page,
                extra_pages,
                None,
                allow_restore,
                render_preference,
                preview_passkey,
                window_mode,
                false,
                cx,
            );
        });
}

fn vault_placeholder_summary(kind: VaultBackend) -> String {
    match kind {
        VaultBackend::Off => "Off (zero-storage)".to_owned(),
        VaultBackend::OnePassword => "1Password · checking…".to_owned(),
        VaultBackend::Bitwarden => "Bitwarden · checking…".to_owned(),
        VaultBackend::KeePassXc => "KeePassXC · checking…".to_owned(),
        VaultBackend::Pass => "pass · checking…".to_owned(),
        VaultBackend::Gopass => "gopass · checking…".to_owned(),
    }
}

static NEXT_WINDOW_PRIVATE_STEP_ID: AtomicU64 = AtomicU64::new(1);

/// App-level broker socket owner (`Astra P1`).
///
/// Decoupling the Unix broker server from Window 1's `Shell` guarantees that
/// closing the initial window while Window 2 stays open never tears down the
/// broker socket, and all Browser windows share the same owner token & dispatch loop.
struct AppBroker {
    server: Option<BrokerBridgeServer>,
    private_step_windows: Arc<Mutex<BTreeSet<u64>>>,
    private_step_flag: Option<Arc<AtomicBool>>,
    _dispatch_task: Option<Task<()>>,
}

impl gpui::Global for AppBroker {}

type PrivateStepSyncHandle = (Arc<Mutex<BTreeSet<u64>>>, Arc<AtomicBool>);

struct WindowPrivateStepGuard {
    id: u64,
    sync: Option<PrivateStepSyncHandle>,
}

impl WindowPrivateStepGuard {
    fn new(cx: &App) -> Self {
        let id = NEXT_WINDOW_PRIVATE_STEP_ID.fetch_add(1, Ordering::Relaxed);
        let sync = cx.try_global::<AppBroker>().and_then(|broker| {
            broker
                .private_step_flag
                .as_ref()
                .map(|flag| (Arc::clone(&broker.private_step_windows), Arc::clone(flag)))
        });
        Self { id, sync }
    }

    fn set_active(&self, active: bool) {
        if let Some((ref windows, ref flag)) = self.sync
            && let Ok(mut guard) = windows.lock()
        {
            if active {
                guard.insert(self.id);
            } else {
                guard.remove(&self.id);
            }
            flag.store(!guard.is_empty(), Ordering::SeqCst);
        }
    }
}

impl Drop for WindowPrivateStepGuard {
    fn drop(&mut self) {
        self.set_active(false);
    }
}

fn ensure_app_broker_started(cx: &mut App) {
    if cx.try_global::<AppBroker>().is_some() {
        return;
    }
    let mut server = BrokerBridgeServer::try_start_from_env();
    let private_step_flag = server.as_ref().map(BrokerBridgeServer::private_step_flag);
    let dispatch_task = server
        .as_mut()
        .and_then(BrokerBridgeServer::take_request_rx)
        .map(|req_rx| {
            cx.spawn(async move |cx| {
                while let Ok(envelope) = req_rx.recv().await {
                    cx.update(|app| {
                        dispatch_broker_envelope_to_open_window(envelope, app);
                    });
                }
            })
        });
    cx.set_global(AppBroker {
        server,
        private_step_windows: Arc::new(Mutex::new(BTreeSet::new())),
        private_step_flag,
        _dispatch_task: dispatch_task,
    });
    cx.on_app_quit(|cx| {
        let broker = cx
            .try_global::<AppBroker>()
            .is_some()
            .then(|| {
                cx.update_global::<AppBroker, _>(|b, _| {
                    b._dispatch_task = None;
                    b.server.take()
                })
            })
            .flatten();
        let bg = cx.background_executor().clone();
        async move {
            if let Some(srv) = broker {
                bg.spawn(async move {
                    srv.shutdown();
                })
                .await;
            }
        }
    })
    .detach();
}

fn dispatch_broker_envelope_to_open_window(envelope: BrokerRequestEnvelope, cx: &mut App) {
    let active_win_id = cx.active_window().map(|w| w.window_id());
    let target = cx.try_global::<OpenBrowserWindows>().and_then(|reg| {
        let live: Vec<_> = reg
            .entries
            .iter()
            .filter_map(|(win_handle, shell_weak)| {
                let shell = shell_weak.upgrade()?;
                let mode = shell.read(cx).window_mode;
                Some((*win_handle, shell, mode))
            })
            .collect();
        live.iter()
            .find(|(h, _, mode)| {
                *mode == WindowMode::Browser && Some(h.window_id()) == active_win_id
            })
            .or_else(|| {
                live.iter()
                    .rev()
                    .find(|(_, _, mode)| *mode == WindowMode::Browser)
            })
            .or_else(|| live.last())
            .map(|(h, s, _)| (*h, s.clone()))
    });
    if let Some((win_handle, shell)) = target {
        let mut pending = Some(envelope);
        let updated = win_handle.update(cx, |_, window, cx| {
            if let Some(env) = pending.take() {
                shell.update(cx, |shell, cx| {
                    shell.handle_broker_request(env, window, cx);
                });
            }
        });
        if updated.is_err()
            && let Some(env) = pending
        {
            let _ = env.reply_tx.send(omasium_protocol::ActionResponse::err(
                &env.request,
                omasium_protocol::ActionStatus::Disconnected,
                "window_unavailable",
                "target browser window closed before handling request",
            ));
        }
    } else {
        let _ = envelope
            .reply_tx
            .send(omasium_protocol::ActionResponse::err(
                &envelope.request,
                omasium_protocol::ActionStatus::Disconnected,
                "no_browser_window",
                "no active Omasium browser window available",
            ));
    }
}

/// Process-wide registry of open `Shell` entities paired with their `gpui_base::Root`
/// window handles so same-process Peek promotion and cross-window coordination resolve
/// live Browser windows directly without downcasting `Root` to `Shell`.
#[derive(Default)]
struct OpenBrowserWindows {
    entries: Vec<(gpui::WindowHandle<gpui_base::Root>, WeakEntity<Shell>)>,
}

impl gpui::Global for OpenBrowserWindows {}

#[allow(clippy::too_many_arguments)]
fn open_omasium_window(
    page: Page,
    extra_pages: Vec<Page>,
    detached_transfer: Option<(DetachedTabTransfer, Option<DetachedSurfaceSnapshot>)>,
    allow_restore: bool,
    render_preference: RenderPreference,
    preview_passkey: Option<PasskeyPreviewStage>,
    window_mode: WindowMode,
    is_secondary_window: bool,
    cx: &mut App,
) {
    if window_mode == WindowMode::Browser {
        ensure_app_broker_started(cx);
    }
    let options = WindowOptions {
        app_id: Some(window_mode.app_id().into()),
        titlebar: None,
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            window_mode.default_size(),
            cx,
        ))),
        window_min_size: Some(window_mode.min_size()),
        ..Default::default()
    };
    let title = window_mode.window_title();
    let opening = cx.open_window(options, move |window, cx| {
        window.set_window_title(title);
        let shell = cx.new(|cx| {
            Shell::new(
                page,
                extra_pages,
                detached_transfer,
                allow_restore,
                render_preference,
                preview_passkey,
                window_mode,
                is_secondary_window,
                window,
                cx,
            )
        });
        let shell_weak = shell.downgrade();
        let root = cx.new(|cx| gpui_base::Root::new(shell, window, cx));
        if let Some(root_handle) = window.window_handle().downcast::<gpui_base::Root>() {
            if cx.try_global::<OpenBrowserWindows>().is_none() {
                cx.set_global(OpenBrowserWindows::default());
            }
            cx.update_global::<OpenBrowserWindows, _>(|reg, _| {
                reg.entries.retain(|(_, w)| w.upgrade().is_some());
                reg.entries.push((root_handle, shell_weak));
            });
        }
        root
    });
    cx.spawn(async move |_| {
        if let Err(error) = opening.await {
            eprintln!("omasium: cannot open window: {error:#}");
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_resolve_local_pages_web_urls_and_search_while_blocking_unsafe_schemes() {
        for page in [
            Page::Start,
            Page::About,
            Page::SurfaceTest,
            Page::Web(Route::Journal),
            Page::Web(Route::Draft),
            Page::Web(Route::Geometry),
            Page::Web(Route::Controls),
        ] {
            assert_eq!(Page::resolve(page.address()), Some(page));
        }
        assert_eq!(Page::resolve("  omasium://about "), Some(Page::About));
        assert_eq!(
            Page::resolve("https://example.com"),
            Some(Page::Web(Route::Web("https://example.com".into())))
        );
        assert_eq!(
            Page::resolve("google.com"),
            Some(Page::Web(Route::Web("https://google.com".into())))
        );
        assert_eq!(
            Page::resolve("google"),
            Some(Page::Web(Route::Web(
                "https://www.google.com/search?q=google".into()
            )))
        );
        for other in [
            "",
            "omasium://about/extra",
            "omasium://draft//",
            "file:///",
            "javascript:alert(1)",
            "data:text/html,hi",
        ] {
            assert_eq!(Page::resolve(other), None);
        }
    }

    #[test]
    fn format_date_prefix_formats_utc_epoch_days_accurately() {
        // 2026-12-17 00:00:00 UTC -> 20804 days * 86_400_000 ms
        assert_eq!(format_date_prefix(0), "1970-01-01");
        assert_eq!(format_date_prefix(1_797_465_600_000), "2026-12-17");
    }
}

mod a11y_view;
mod adapter;
mod agent_access;
mod bookmark_import;
mod commands;
mod confirmation;
mod engine;
mod favicons;
mod host_router;
mod inspect_agent;
mod look;
mod media_details;
mod page_input;
mod presentation;
mod profile_backup;
mod recovery;
mod session;
mod shell;
mod site_details;
use session::{Session, Startup};
mod shell_auth;
mod shell_context;
mod shell_reader;
mod theme;
mod web;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::{
    AnyElement, App, Bounds, ClipboardItem, Context, CursorStyle, Entity, FocusHandle, Focusable,
    FontWeight, KeyBinding, KeyDownEvent, Modifiers, ModifiersChangedEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Role, StyleRefinement, Task,
    WeakEntity, Window, WindowBounds, WindowOptions, actions, canvas, div, prelude::*, px, rgb,
};
use gpui_base::input::{InputAccessibility, InputEvent, InputState, TextareaState};
use omasium::diagnostics::{
    CHECK_FRAMES_USAGE, CheckFramesOptions, FrameMode, ReportInputs, build_report,
    cef_to_vk_format_name, evaluate_case, format_summary, parse_modifier, skipped_case,
};
use omasium::gpu_surface::{
    GpuSurfaceToken, create_synthetic_checkerboard_surface, to_consumer_capabilities,
};
use omasium::pointer::{KineticScroller, PointerButton};
use omasium::{Control, RenderMode, Route, frame_rate_from_interval};
use omasium_config::{ConfigManager, PanelTab, VaultBackend};
use omasium_core::{PinId, RailEntry, SplitAxis, SplitPane, TabId, Ulid, UlidGenerator};
use omasium_engine::ViewId;
use omasium_library::expand_tilde;
use omasium_notes::{NoteAccessContext, NoteScope, NotesError, NotesStore};
use omasium_store::{BookmarkRecord, NoteMetaRecord, NoteScopeKind, ReadingItemRecord, ShieldMode};

use page_input::PageInput;
use shell::agent_tab::{
    AgentLaunchContext, AgentTabController, default_omasium_socket_path,
    detect_omarchy_default_agent, resolve_agent_project_dir,
};
use shell::archive::{
    ArchiveAction, ArchiveEntry, ArchiveScope, query_profile_archive, render_archive_page,
};
use shell::automation_bridge::{
    LiveCdpBridge, LiveTabTarget, is_live_automation_action, spawn_live_automation_action,
};
use shell::broker_bridge::{
    BrokerBridgeServer, BrokerRequestEnvelope, dispatch_broker_action_with_access,
};
use shell::cef_engine::{
    DetachedTabTransfer, Page, ShellController, open_default_store, store_to_wire_shield_mode,
};
use shell::desktop_drag::export_download_uri_to_wayland;
use shell::devtools::{DevToolsDock, DevToolsDrawerState, render_devtools_header};
use shell::extensions::ExtensionsManager;
use shell::find_bar::{FindBarState, count_text_matches, render_find_bar};
use shell::host_protocol::HostCommand;
use shell::icons::{Icon, icon_svg, keybind_tooltip};
use shell::layout::{
    PanelPresentation, RAIL_WIDTH, TOP_BAR_HEIGHT, UltraNarrowSide, WorkspaceSwitcherPlacement,
    clamp_rail_width,
};
use shell::omarchy_bridge::{
    MprisBridge, await_mpris_shutdown, decision_url, resolve_cli_launch_url,
};
use shell::origin::{host_from_url, tab_display_label};
use shell::overview::{collect_overview_sections, render_overview_page};
use shell::palette::{PaletteAction, PaletteItem, PaletteSources, build_palette_results};
use shell::panel::{
    RightPanelState, RightPanelSurface, config_shield_to_store, open_note_in_external_editor,
    open_path_with_xdg, page_has_note, render_right_panel, resolve_active_note_key,
    reveal_path_in_folder, save_note_with_privacy_guard,
};
use shell::passkey_modal::{PasskeyModalSession, PasskeyPreviewStage};
use shell::peek_pip::{WindowMode, render_peek_bar, render_pip_bar};
use shell::permissions::{
    PendingExternalProtocolPrompt, PendingPermissionPrompt, external_protocol_permission_key,
    launch_external_protocol_url, render_external_protocol_prompt_card,
    render_permission_prompt_card, resolve_external_protocol_handler,
};
use shell::rail::{RailDragItem, render_left_rail};
use shell::reader_view::{
    ReaderImageCache, ReaderSnapshotManager, ReaderTabState, render_reader_viewport,
};
use shell::settings::{SettingsSection, SettingsSnapshot, render_settings_page};
use shell::shortcuts::{
    EscapeAction, EscapeContext, FocusRegion, HELD_CTRL_HINT_DELAY, HeldCtrlHints,
    HeldCtrlTransition, cycle_focus_region, resolve_escape_action,
};
use shell::sync_bridge::LiveSyncManager;
use shell::topbar::{compute_download_pill, compute_folded_audio_pill, render_top_bar};
use shell::trust_surfaces::{SupervisionManager, render_connected_tab_banner};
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

pub(crate) struct PendingReaderImageRequest {
    pub(crate) view_id: ViewId,
    pub(crate) is_private: bool,
    pub(crate) url: String,
}

pub(crate) struct Shell {
    pub(crate) controller: ShellController,
    pub(crate) config_manager: ConfigManager,
    pub(crate) notes_store: NotesStore,
    pub(crate) ulids: UlidGenerator,
    pub(crate) render_preference: RenderPreference,
    pub(crate) window_mode: WindowMode,
    pub(crate) app_launch: Option<WebAppLaunch>,
    pub(crate) focus: FocusHandle,
    pub(crate) rail_focus: FocusHandle,
    pub(crate) right_panel_focus: FocusHandle,
    pub(crate) agent_focus: FocusHandle,
    pub(crate) dialog_close_focus: FocusHandle,
    pub(crate) passkey_modal_focus: FocusHandle,
    pub(crate) vault_modal_focus: FocusHandle,
    pub(crate) trust_modal_focus: FocusHandle,
    pub(crate) focus_region: FocusRegion,
    pub(crate) address: Entity<InputState>,
    pub(crate) address_editing: bool,
    pub(crate) palette_input: Entity<InputState>,
    pub(crate) archive_filter: Entity<InputState>,
    pub(crate) overview_filter_input: Entity<InputState>,
    pub(crate) read_filter: Entity<InputState>,
    pub(crate) saved_filter: Entity<InputState>,
    pub(crate) history_filter: Entity<InputState>,
    pub(crate) downloads_filter: Entity<InputState>,
    pub(crate) new_workspace_input: Entity<InputState>,
    pub(crate) rail_folder_input: Entity<InputState>,
    pub(crate) bookmark_folder_input: Entity<InputState>,
    pub(crate) zap_selector_input: Entity<InputState>,
    pub(crate) extension_path_input: Entity<InputState>,
    pub(crate) find_input: Entity<InputState>,
    pub(crate) note_textarea: Entity<TextareaState>,
    pub(crate) note_syncing_programmatically: bool,
    pub(crate) page_input: Entity<PageInput>,
    pub(crate) invalid: bool,
    pub(crate) engine: Option<String>,
    pub(crate) chrome: ShellChromeState,
    pub(crate) right_panel: RightPanelState,
    pub(crate) agent_tab: AgentTabController,
    pub(crate) reader_tabs: BTreeMap<TabId, ReaderTabState>,
    pub(crate) reader_snapshots: ReaderSnapshotManager,
    pub(crate) reader_images: ReaderImageCache,
    pub(crate) next_reader_image_req_id: u64,
    pub(crate) pending_reader_images: BTreeMap<u64, PendingReaderImageRequest>,
    pub(crate) reader_snapshot_timeouts: BTreeMap<u64, Task<()>>,
    pub(crate) reader_kinetic: KineticScroller,
    pub(crate) reader_scroll_inertia_task: Option<Task<()>>,
    pub(crate) reader_scroll_tab: Option<TabId>,
    pub(crate) presentation: presentation::Presentations,
    pub(crate) pending_reader_nav_timeouts: BTreeMap<ViewId, Task<()>>,
    pub(crate) split_resize_drag: Option<(f32, f32, f32, SplitAxis)>,
    pub(crate) rail_width: f32,
    pub(crate) rail_resize_drag: Option<(f32, f32)>,
    pub(crate) devtools_drawer: Option<DevToolsDrawerState>,
    pub(crate) devtools_resize_drag: Option<(f32, f32, DevToolsDock)>,
    pub(crate) find_bar: FindBarState,
    pub(crate) pending_permissions: Vec<PendingPermissionPrompt>,
    pub(crate) pending_external_protocols: Vec<PendingExternalProtocolPrompt>,
    pub(crate) next_external_protocol_prompt_id: u64,
    pub(crate) pending_before_unload: Option<(ViewId, bool)>,
    pub(crate) next_pdf_request_id: u64,
    pub(crate) held_ctrl: HeldCtrlHints,
    pub(crate) ctrl_hint_task: Option<Task<()>>,
    pub(crate) switcher_delay_task: Option<Task<()>>,
    checking_updates: bool,
    restart_available: bool,
    pub(crate) toast_task: Option<Task<()>>,
    pub(crate) download_pill_task: Option<Task<()>>,
    pub(crate) mpris: MprisBridge,
    pub(crate) _mpris_cmd_task: Option<Task<()>>,
    pub(crate) private_step_guard: WindowPrivateStepGuard,
    bookmark_undo: Option<bookmark_import::BookmarkUndo>,
    site_preview: Option<site_details::SitePreview>,
    pub(crate) native_passkeys: std::collections::BTreeSet<(ViewId, String)>,
    pub(crate) passkey_session: Option<PasskeyModalSession>,
    pub(crate) passkey_poll_task: Option<Task<()>>,
    pub(crate) vault_session: Option<VaultPickerSession>,
    pub(crate) vault_summary_cache: (VaultBackend, String),
    pub(crate) vault_probe_inflight: bool,
    pub(crate) supervision: SupervisionManager,
    access: agent_access::Access,
    pub(crate) agent_controlled_tabs: BTreeMap<TabId, AgentTabActivity>,
    pub(crate) extensions_manager: ExtensionsManager,
    pub(crate) cdp_bridge: Arc<LiveCdpBridge>,
    pub(crate) sync_manager: std::rc::Rc<std::cell::RefCell<LiveSyncManager>>,
    pub(crate) _ram_ticker_task: Option<Task<()>>,
    pub(crate) host: Option<LiveHost>,
    pub(crate) views: BTreeMap<ViewId, TabSurface>,
    pub(crate) favicons_by_view: BTreeMap<ViewId, (Option<String>, Arc<gpui::Image>)>,
    favicons: favicons::Cache,
    pub(crate) bound_input_view: Option<ViewId>,
    pub(crate) last_synced_color_scheme: Option<(bool, u32)>,
    pub(crate) last_disconnect_error: Option<String>,
    pub(crate) synthetic_surface: Option<SyntheticSurfaceState>,
    pub(crate) surface_registry: Option<Arc<gpui_renderer_wgpu::ExternalSurfaceRegistry>>,
    pub(crate) chrome_flags_cache: std::cell::RefCell<Option<ChromeFlagsCacheEntry>>,
    pub(crate) topbar_view: Entity<TopBarView>,
    pub(crate) left_rail_view: Entity<LeftRailView>,
    pub(crate) right_panel_view: Entity<RightPanelView>,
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
                shell.restart_available,
                download_pill,
                audio_pill,
                downloads_panel_open,
                media_popover_open,
                reader_active,
                shell.active_styler_font(),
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(shell_entity) = self.shell.upgrade() else {
            return div().w(px(RAIL_WIDTH)).h_full().into_any_element();
        };
        let theme = cx.global::<Theme>().clone();
        shell_entity.update(cx, |shell, shell_cx| {
            let layout = shell.chrome_layout(window);
            render_left_rail(
                shell,
                &shell.controller,
                PanelPresentation::Docked,
                layout.effective_rail_width,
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

/// How long an agent-controlled tab keeps its visual highlight & RAM-freeze guard after the
/// last automation op completes so the owner can see at a glance which tab an agent is using.
pub(crate) const AGENT_TAB_HOLD_TTL: Duration = Duration::from_secs(90);

/// Per-tab live tracking of broker/agent automation activity.
#[derive(Clone, Debug)]
pub(crate) struct AgentTabActivity {
    pub(crate) client_label: String,
    pub(crate) caller_key: String,
    pub(crate) in_flight: usize,
    pub(crate) paused: bool,
    pub(crate) last_active: Instant,
}

/// View-model snapshot rendered on left-rail tab/pin rows when an agent controls a tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentTabBadge {
    pub(crate) client_label: String,
    pub(crate) working: bool,
    pub(crate) paused: bool,
}

fn caller_agent_identity(caller: &omasium_broker::CallerIdentity) -> (String, String) {
    let summary = caller.summary();
    let label = summary
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| "Agent".to_owned());
    (label, summary.id)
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
                // Changing over loads every page again, so a window whose pages fell back to
                // software keeps them there. The next window tries the GPU.
                let fell_back = self.host.as_ref().is_some_and(|host| {
                    host.mode == RenderMode::Software && !host.shared.is_closed()
                }) && self
                    .surface_registry
                    .as_ref()
                    .is_some_and(|registry| registry.has_failed());
                if has_wayland && supports_dmabuf && !fell_back {
                    RenderMode::Accelerated
                } else {
                    RenderMode::Software
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        page: Page,
        extra_pages: Vec<Page>,
        detached_transfer: Option<(DetachedTabTransfer, Option<DetachedSurfaceSnapshot>)>,
        allow_restore: bool,
        render_preference: RenderPreference,
        preview_passkey: Option<PasskeyPreviewStage>,
        window_mode: WindowMode,
        app_launch: Option<WebAppLaunch>,
        snapshot: Option<omasium_store::SessionSnapshot>,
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
        if let Some(snapshot) = &snapshot {
            for profile in &snapshot.profiles {
                config_manager.register_profile(&profile.name);
            }
        }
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
        let cli_route_expl = if app_launch.is_none()
            && detached_transfer.is_none()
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
        let store = if (window_mode.is_ephemeral() && detached_transfer.is_none())
            || detached_transfer
                .as_ref()
                .is_some_and(|(t, _)| t.is_private)
        {
            None
        } else {
            open_default_store()
        };
        let effective_restore = snapshot.is_some();
        let incoming_tab = detached_transfer.as_ref().map(|(t, _)| t.tab_id);
        let (mut controller, mut initial_effects, adopted_surface) =
            if let Some((transfer, surf_snap)) = detached_transfer {
                let (ctrl, fx) = ShellController::new_with_detached_tab(&transfer, store);
                (ctrl, fx, surf_snap)
            } else if let Some(launch) = &app_launch {
                let (ctrl, fx) = ShellController::new_in_profile(
                    initial_page.clone(),
                    store,
                    launch.profile.as_ref(),
                );
                (ctrl, fx, None)
            } else {
                let (ctrl, fx) = ShellController::new_from_snapshot(
                    initial_page.clone(),
                    store,
                    snapshot.as_ref(),
                );
                (ctrl, fx, None)
            };
        let session = cx
            .try_global::<Session>()
            .filter(|_| app_launch.is_none())
            .cloned();
        controller.set_session_owner(session.clone(), window.window_handle().window_id().as_u64());
        let restored_ok = snapshot
            .as_ref()
            .is_none_or(|snapshot| snapshot.tabs.iter().all(|t| controller.tab(t.id).is_some()));
        let mut extra_pages = extra_pages;
        if snapshot.as_ref().is_some_and(|s| !s.tabs.is_empty())
            && !allow_restore
            && routed_workspace.is_none()
        {
            extra_pages.insert(0, initial_page.clone());
        }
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
        let sync_manager = if window_mode.is_ephemeral() || controller.store().is_none() {
            std::rc::Rc::new(std::cell::RefCell::new(LiveSyncManager::ephemeral(
                Default::default(),
                sync_data_dir.join("sync"),
            )))
        } else if let Some(shared) = cx.try_global::<SharedSync>() {
            shared.0.clone()
        } else {
            let manager =
                LiveSyncManager::open(cfg.sync.clone(), &sync_data_dir).unwrap_or_else(|err| {
                    eprintln!("omasium: cannot load sync identity, disabling sync: {err}");
                    LiveSyncManager::ephemeral(Default::default(), sync_data_dir.join("sync"))
                });
            let shared = std::rc::Rc::new(std::cell::RefCell::new(manager));
            cx.set_global(SharedSync(shared.clone()));
            shared
        };
        if let Some(store) = controller.store() {
            sync_manager.borrow_mut().track_library(store);
        }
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
                        } else if let Some(page) = Page::resolve_with_search(
                            &value,
                            &this.config_manager.config().browsing.search_url,
                        ) {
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
            this.sync_page_styles(cx);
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
            if let Some(owner) = cx.try_global::<Session>() {
                owner.flush();
            }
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

        if let Some(session) = cx.try_global::<Session>().cloned() {
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                    if this.upgrade().is_none() {
                        break;
                    }
                    if let Some(message) = session.take_error() {
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.show_toast(&message, window, cx)
                        });
                    }
                }
            })
            .detach();
        }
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
        let initial_rail_width = controller
            .store()
            .and_then(|s| s.get_preference("ui.rail_width.v1").ok().flatten())
            .and_then(|raw| raw.parse::<f32>().ok())
            .map(clamp_rail_width)
            .unwrap_or(RAIL_WIDTH);
        let mut shell = Self {
            controller,
            config_manager,
            notes_store,
            ulids: UlidGenerator::independent(),
            render_preference,
            window_mode,
            app_launch,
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
            presentation: Default::default(),
            pending_reader_nav_timeouts: BTreeMap::new(),
            split_resize_drag: None,
            rail_width: initial_rail_width,
            rail_resize_drag: None,
            devtools_drawer: None,
            devtools_resize_drag: None,
            find_bar: FindBarState::default(),
            pending_permissions: Vec::new(),
            pending_external_protocols: Vec::new(),
            next_external_protocol_prompt_id: 1,
            pending_before_unload: None,
            next_pdf_request_id: 1,
            held_ctrl: HeldCtrlHints::new(),
            ctrl_hint_task: None,
            switcher_delay_task: None,
            checking_updates: false,
            restart_available: false,
            toast_task: None,
            download_pill_task: None,
            mpris,
            _mpris_cmd_task: mpris_cmd_task,
            private_step_guard,
            bookmark_undo: None,
            site_preview: None,
            native_passkeys: Default::default(),
            passkey_session: None,
            passkey_poll_task: None,
            vault_session: None,
            vault_summary_cache: initial_vault_summary,
            vault_probe_inflight: false,
            supervision: SupervisionManager::new(),
            access: Default::default(),
            agent_controlled_tabs: BTreeMap::new(),
            extensions_manager,
            cdp_bridge,
            sync_manager,
            _ram_ticker_task: Some(ram_ticker_task),
            host: None,
            views: BTreeMap::new(),
            favicons_by_view: BTreeMap::new(),
            favicons: cx.default_global::<favicons::Cache>().clone(),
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
        shell.controller.save_session_snapshot();
        if let Some(owner) = session {
            if effective_restore && restored_ok {
                owner.restored();
            }
            if let Some(id) = incoming_tab
                && shell.controller.tab(id).is_some()
            {
                owner.resume();
            }
        }
        if window_mode == WindowMode::Browser
            && preview_passkey.is_none()
            && (cx.try_global::<Session>().is_none() || !restored_ok)
        {
            shell.show_toast(
                "Session saving unavailable. Previous session preserved.",
                window,
                cx,
            );
        }
        shell.watch_installation(cx);
        shell.tick_ram_engine(window, cx);
        shell.sync_active_native_page(window, cx);
        shell.sync_note_editor_for_active_tab(window, cx);
        shell.focus_page(window, cx);
        if let Some(stage) = preview_passkey {
            shell.open_passkey_preview(stage, window, cx);
        }
        shell
    }

    pub(crate) fn now_wall_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(0))
            .unwrap_or(0)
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

    pub(crate) fn cancel_mru_cycle(&mut self) {
        self.switcher_delay_task = None;
        self.chrome.switcher_visible = false;
        self.controller.cancel_mru();
    }

    pub(crate) fn sync_note_preview_cache(&mut self, cx: &App) {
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

    pub(crate) fn show_toast_bg(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.show_timed_hint(message, Duration::from_millis(2400), cx);
    }

    pub(crate) fn show_timed_hint(
        &mut self,
        message: impl Into<String>,
        duration: Duration,
        cx: &mut Context<Self>,
    ) {
        self.chrome.toast_message = Some(message.into());
        self.toast_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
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

    pub(crate) fn active_chrome_flags(&self) -> (bool, bool) {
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

    /// Reconcile GPUI and CEF input after a foreground tab switch or an
    /// explicit input action. A read or a background target never takes focus.
    fn focus_broker_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !window.is_window_active()
            || self.chrome.overlay.is_some()
            || self.supervision.active_modal.is_some()
            || window.has_active_prompt()
            || self.is_private_step_active()
            || self.passkey_session.is_some()
            || self.is_active_tab_in_reader()
            || self.devtools_drawer.is_some_and(|d| d.focused)
            || self.controller.active_view_id().is_none()
        {
            return;
        }
        self.bind_page_input_for_active_view(window, cx);
        self.focus_page(window, cx);
        // The input controller suppresses duplicate transitions. A view
        // change can leave Chromium unfocused while GPUI still owns the page.
        if self.page_input.read(cx).page_input_enabled()
            && let Some(view_id) = self.bound_input_view
        {
            self.send_to_view(view_id, Control::Focus(true));
        }
    }

    pub(crate) fn handle_broker_request(
        &mut self,
        envelope: BrokerRequestEnvelope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cfg = self.config_manager.config().clone();
        let cfg_dir = self.config_manager.config_dir().to_path_buf();
        self.reconcile_approval(window, cx);
        let private_step_suspended = self.is_private_step_active();
        let action_name = envelope.request.action.as_str().to_owned();

        // Dedicated per-target human consent flows (never bundled into general browsing grants).
        if action_name == "page.canvas_view" {
            self.handle_canvas_view_broker_request(envelope, window, cx);
            return;
        }
        if action_name == "page.choose_file" {
            self.handle_choose_file_broker_request(envelope, window, cx);
            return;
        }
        if action_name == "shell.ui_tree" {
            if !envelope.caller.is_owner() {
                let _ = envelope
                    .reply_tx
                    .send(omasium_protocol::ActionResponse::err(
                        &envelope.request,
                        omasium_protocol::ActionStatus::Denied,
                        "owner_authority_required",
                        "shell.ui_tree is strictly owner-only",
                    ));
                return;
            }
            let include_tabs = envelope
                .request
                .args
                .get("include_tabs")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let snapshot = chrome_tree::capture_chrome_tree(self, window, cx, include_tabs);
            let resp = match serde_json::to_value(&snapshot) {
                Ok(val) => omasium_protocol::ActionResponse::ok(&envelope.request, val),
                Err(err) => omasium_protocol::ActionResponse::err(
                    &envelope.request,
                    omasium_protocol::ActionStatus::Unsupported,
                    "serialization_failed",
                    err.to_string(),
                ),
            };
            let _ = envelope.reply_tx.send(resp);
            return;
        }

        let external_access = match self.external_access(&envelope, window, cx) {
            Ok(outcome) => outcome,
            Err(response) => {
                let _ = envelope.reply_tx.send(*response);
                return;
            }
        };
        // Wave 3 · Live internal CEF CDP automation actions (`page.snapshot`, `page.click`,
        // `page.fill`, `page.press`, `page.wait`, `page.eval`, `page.extract_markdown`, `workflow.run`).
        // Origin-only `page.wait` (`origin` / `origin_not`) and `page.origin` run strictly on
        // browser-side tab metadata (zero DOM snapshot / zero CDP) in `dispatch_broker_action_with_private_step`.
        if is_live_automation_action(&action_name)
            && !crate::shell::broker_bridge::is_origin_only_wait_request(&envelope.request)
        {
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
            let target_tab = match envelope
                .request
                .target
                .tab_id
                .as_deref()
                .or_else(|| envelope.request.args.get("tab_id").and_then(|v| v.as_str()))
            {
                Some(raw) => raw
                    .parse::<TabId>()
                    .ok()
                    .and_then(|tid| self.controller.tab(tid)),
                None => self.controller.active_tab(),
            };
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
            let tab_id = tab.id;
            let tab_is_private = tab.is_private;
            let tab_url = tab.current_url.clone();
            let tab_title = tab.title.clone();
            let needs_bg_wake =
                tab.view_id.is_none() || tab.tier() == omasium_core::TabLifecycleTier::T3Frozen;
            let view_id = if needs_bg_wake {
                match self.controller.wake_tab_in_background(tab_id) {
                    Ok((woken_vid, effects)) => {
                        self.apply_engine_effects(effects, window, cx);
                        woken_vid
                    }
                    Err(_) => {
                        let _ = envelope
                            .reply_tx
                            .send(omasium_protocol::ActionResponse::err(
                                &envelope.request,
                                omasium_protocol::ActionStatus::Unsupported,
                                "tab_not_web_view",
                                "target tab does not have a live CEF web view",
                            ));
                        return;
                    }
                }
            } else {
                match tab.view_id {
                    Some(vid) => vid,
                    None => {
                        let _ = envelope
                            .reply_tx
                            .send(omasium_protocol::ActionResponse::err(
                                &envelope.request,
                                omasium_protocol::ActionStatus::Unsupported,
                                "tab_not_web_view",
                                "target tab does not have a live CEF web view",
                            ));
                        return;
                    }
                }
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
                tab_id: tab_id.to_string(),
                view_id: view_id.raw(),
                url: tab_url,
                title: tab_title,
                document_revision: doc_rev,
                is_private: tab_is_private,
                profile_name: self.controller.active_profile_name(),
            };
            if matches!(
                action_name.as_str(),
                "page.click" | "page.fill" | "page.press" | "page.select_option"
            ) && self.controller.active_view_id() == Some(view_id)
                && envelope
                    .request
                    .target
                    .document_id
                    .is_none_or(|id| id == doc_rev)
            {
                self.focus_broker_page(window, cx);
            }
            self.mark_tab_agent_active(tab_id, &envelope.caller, true, window, cx);
            let (done_tx, done_rx) = async_channel::bounded::<()>(1);
            cx.spawn(async move |this, cx| {
                let _ = done_rx.recv().await;
                let _ = this.update(cx, |shell, cx| {
                    shell.finish_tab_agent_op(tab_id, cx);
                });
            })
            .detach();
            spawn_live_automation_action(
                envelope.caller,
                envelope.request,
                target,
                Arc::clone(&self.cdp_bridge),
                sender,
                Some(cfg_dir.join("workflows")),
                envelope.reply_tx,
                Some(Box::new(move || {
                    let _ = done_tx.try_send(());
                })),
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
                | "tab.attach"
                | "tab.move"
                | "tab.reorder"
                | "tab.split"
                | "tab.swap_panes"
                | "tab.flip_split"
                | "tab.unsplit"
                | "tab.focus_pane"
                | "tab.split_ratio"
                | "peek.open"
                | "peek.promote"
                | "peek.close"
                | "pip.open"
                | "pip.toggle"
                | "pip.close"
        ) {
            self.handle_window_broker_action(envelope, external_access.organize, window, cx);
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

        if action_name == "profile.create" && envelope.caller.is_owner() {
            use omasium_protocol::{ActionResponse, ActionStatus};
            let req = &envelope.request;
            let name = req
                .args
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim();
            let response = if self.window_mode != WindowMode::Browser
                || self.controller.is_private_workspace_active()
                || name.is_empty()
                || name.len() > 64
                || name.chars().any(char::is_control)
                || name.eq_ignore_ascii_case("private")
                || self
                    .controller
                    .store()
                    .and_then(|s| s.load_profiles().ok())
                    .is_some_and(|profiles| {
                        profiles.iter().any(|p| p.name.eq_ignore_ascii_case(name))
                    }) {
                ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "invalid_profile",
                    "Enter a profile name in an ordinary browser window",
                )
            } else {
                match self.controller.create_profile(name) {
                    Ok(id) => {
                        self.config_manager.register_profile(name);
                        ActionResponse::ok(
                            req,
                            serde_json::json!({"profile_id":id.to_string(),"name":name}),
                        )
                    }
                    Err(err) => {
                        ActionResponse::err(req, ActionStatus::Unsupported, "profile_error", err)
                    }
                }
            };
            let _ = envelope.reply_tx.send(response);
            cx.notify();
            return;
        }

        if action_name == "settings.open" && envelope.caller.is_owner() {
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

        let previous_tab = self.controller.active_tab_id();
        let (resp, ui_fx) = dispatch_broker_action_with_access(
            &envelope.caller,
            &envelope.request,
            &mut self.controller,
            &mut self.right_panel,
            Some(self.mpris.controller().as_ref()),
            &cfg,
            &cfg_dir,
            private_step_suspended,
            &external_access,
            &mut self.access.client_org_batches,
        );
        self.apply_broker_ui_effects(ui_fx, window, cx);
        let is_background_op = resp
            .result
            .as_ref()
            .and_then(|v| v.get("background"))
            .and_then(|v| v.as_bool())
            == Some(true)
            || (action_name == "tab.open"
                && resp
                    .result
                    .as_ref()
                    .and_then(|v| v.get("activated"))
                    .and_then(|v| v.as_bool())
                    == Some(false));
        if resp.status == omasium_protocol::ActionStatus::Ok
            && (matches!(
                action_name.as_str(),
                "tab.navigate"
                    | "tab.reload"
                    | "tab.back"
                    | "tab.forward"
                    | "page.origin"
                    | "page.wait"
            ) || (action_name == "tab.open"
                && (is_background_op || !envelope.caller.is_owner())))
        {
            let target_tid = resp
                .result
                .as_ref()
                .and_then(|v| v.get("tab_id"))
                .and_then(|v| v.as_str())
                .or(envelope.request.target.tab_id.as_deref())
                .and_then(|raw| raw.parse::<TabId>().ok())
                .or_else(|| self.controller.active_tab_id());
            if let Some(tid) = target_tid {
                self.mark_tab_agent_active(tid, &envelope.caller, false, window, cx);
            }
        }
        // Act on the actual result. Background opens/navigations and failed navigation
        // must leave an unrelated approval and the user's keyboard alone.
        let mut resp = resp;
        if resp.status == omasium_protocol::ActionStatus::Ok
            && !is_background_op
            && (self.controller.active_tab_id() != previous_tab
                || matches!(
                    action_name.as_str(),
                    "tab.activate" | "tab.focus" | "tab.navigate"
                ))
        {
            if matches!(action_name.as_str(), "tab.activate" | "tab.focus") {
                // Never steal OS window focus or warp the user's mouse cursor unless the
                // caller explicitly requests desktop foregrounding (`raise_window: true`).
                let raise_window = envelope
                    .request
                    .args
                    .get("raise_window")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if raise_window {
                    let title_hint = self.controller.active_tab().map(|t| t.title.clone());
                    window_dispatch::raise_window_to_foreground(window, title_hint);
                }
                if let Some(obj) = resp.result.as_mut().and_then(|v| v.as_object_mut()) {
                    obj.insert("window_raised".to_owned(), serde_json::json!(raise_window));
                }
            }
            if envelope.caller.is_owner()
                && self.access.pending.is_some()
                && self.chrome.overlay == Some(OverlayKind::TrustModal)
            {
                self.deny_trust_modal(window, cx);
            }
            self.focus_broker_page(window, cx);
        }
        let _ = envelope.reply_tx.send(resp);
        cx.notify();
    }

    pub(crate) fn agent_tab_badge(&self, tab_id: TabId) -> Option<AgentTabBadge> {
        let act = self.agent_controlled_tabs.get(&tab_id)?;
        if act.in_flight > 0 || act.last_active.elapsed() < AGENT_TAB_HOLD_TTL {
            Some(AgentTabBadge {
                client_label: act.client_label.clone(),
                working: act.in_flight > 0,
                paused: act.paused,
            })
        } else {
            None
        }
    }

    pub(crate) fn mark_tab_agent_active(
        &mut self,
        tab_id: TabId,
        caller: &omasium_broker::CallerIdentity,
        async_in_flight: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (client_label, caller_key) = caller_agent_identity(caller);
        let now = Instant::now();
        let entry = self
            .agent_controlled_tabs
            .entry(tab_id)
            .or_insert_with(|| AgentTabActivity {
                client_label: client_label.clone(),
                caller_key: caller_key.clone(),
                in_flight: 0,
                paused: false,
                last_active: now,
            });
        entry.client_label = client_label;
        entry.caller_key = caller_key;
        entry.paused = false;
        entry.last_active = now;
        if async_in_flight {
            entry.in_flight = entry.in_flight.saturating_add(1);
        }
        let effects = self
            .controller
            .set_tab_agent_protection(tab_id, "agent-control", true);
        if !effects.is_empty() {
            self.apply_engine_effects(effects, window, cx);
        }
        cx.notify();
    }

    pub(crate) fn finish_tab_agent_op(&mut self, tab_id: TabId, cx: &mut Context<Self>) {
        if let Some(entry) = self.agent_controlled_tabs.get_mut(&tab_id) {
            entry.in_flight = entry.in_flight.saturating_sub(1);
            entry.last_active = Instant::now();
            cx.notify();
        }
    }

    pub(crate) fn prune_expired_agent_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let expired: Vec<TabId> = self
            .agent_controlled_tabs
            .iter()
            .filter_map(|(&tid, act)| {
                let missing = self.controller.tab(tid).is_none();
                let timed_out =
                    act.in_flight == 0 && act.last_active.elapsed() >= AGENT_TAB_HOLD_TTL;
                (missing || timed_out).then_some(tid)
            })
            .collect();
        if expired.is_empty() {
            return;
        }
        for tid in expired {
            self.agent_controlled_tabs.remove(&tid);
            let effects = self
                .controller
                .set_tab_agent_protection(tid, "agent-control", false);
            if !effects.is_empty() {
                self.apply_engine_effects(effects, window, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn set_agent_tabs_paused_for_session(
        &mut self,
        session_id: &str,
        paused: bool,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        for act in self.agent_controlled_tabs.values_mut() {
            if act.caller_key == session_id {
                act.paused = paused;
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    }

    pub(crate) fn clear_agent_tabs_for_session(
        &mut self,
        session_id: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let to_remove: Vec<TabId> = self
            .agent_controlled_tabs
            .iter()
            .filter_map(|(&tid, act)| match session_id {
                Some(sid) if act.caller_key == sid => Some(tid),
                None => Some(tid),
                _ => None,
            })
            .collect();
        if to_remove.is_empty() {
            return;
        }
        for tid in to_remove {
            self.agent_controlled_tabs.remove(&tid);
            let effects = self
                .controller
                .set_tab_agent_protection(tid, "agent-control", false);
            if !effects.is_empty() {
                self.apply_engine_effects(effects, window, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn handle_sync_broker_action(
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
                let snap = self.sync_manager.borrow().snapshot();
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::to_value(snap).unwrap_or_default(),
                )
            }
            "sync.now" => {
                let result = self.sync_manager.borrow_mut().sync_now(
                    self.controller.store_mut(),
                    now_ms,
                    true,
                );
                match result {
                    Ok(report) => omasium_protocol::ActionResponse::ok(
                        req,
                        serde_json::json!({
                            "report": report,
                            "status": self.sync_manager.borrow().snapshot(),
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
                let result = self.sync_manager.borrow().export_bundle_to_path(
                    std::path::Path::new(path),
                    pass,
                    now_ms,
                );
                match result {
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
                let result = self.sync_manager.borrow_mut().import_bundle_from_path(
                    std::path::Path::new(path),
                    pass,
                    self.controller.store_mut(),
                    now_ms,
                );
                match result {
                    Ok(ops) => omasium_protocol::ActionResponse::ok(
                        req,
                        serde_json::json!({
                            "path": path,
                            "ops_imported": ops,
                            "status": self.sync_manager.borrow().snapshot(),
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
        let result =
            self.sync_manager
                .borrow_mut()
                .sync_now(self.controller.store_mut(), now_ms, true);
        match result {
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

    pub(crate) fn focus_right_panel_surface(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    pub(crate) fn cycle_focus(
        &mut self,
        reverse: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
    pub(crate) fn open_or_toggle_note_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    pub(crate) fn begin_left_rail_resize(
        &mut self,
        start_x: f32,
        click_count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if click_count >= 2 {
            self.rail_width = RAIL_WIDTH;
            self.rail_resize_drag = None;
            self.persist_rail_width();
            self.flush_pending_drag_resize(window, cx);
            cx.notify();
            return;
        }
        self.right_panel.resize_coalescer.reset();
        self.rail_resize_drag = Some((start_x, self.rail_width));
        cx.notify();
    }

    pub(crate) fn finish_left_rail_resize(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.rail_resize_drag.take().is_some() {
            self.persist_rail_width();
            self.flush_pending_drag_resize(window, cx);
            cx.notify();
            true
        } else {
            false
        }
    }

    fn persist_rail_width(&mut self) {
        let now = self.now_wall_ms() as i64;
        let width_str = format!("{}", self.rail_width.round() as i32);
        if let Some(store) = self.controller.store_mut() {
            let _ = store.set_preference("ui.rail_width.v1", Some(&width_str), now);
        }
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
        if self.controller.saved_bookmarks().iter().any(|b| b.id == id)
            && let Some(store) = self.controller.store_mut()
            && matches!(store.soft_delete_bookmark(id, now_ms), Ok(true))
        {
            self.sync_manager
                .borrow_mut()
                .record_bookmark_delete(&id.to_string(), now_ms);
        }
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

    pub(crate) fn index_note_in_store(&mut self, doc: &omasium_notes::NoteDocument) {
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

    pub(crate) fn reload_active_note_if_changed_on_disk(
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

    pub(crate) fn append_selection_to_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    pub(crate) fn build_agent_launch_context(&self, cx: &App) -> AgentLaunchContext {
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

    pub(crate) fn ensure_agent_started_if_active(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    pub(crate) fn poll_agent_status(&mut self, cx: &mut Context<Self>) {
        self.agent_tab.poll_exit();
        if let Some(clip) = self.agent_tab.take_pending_clipboard() {
            cx.write_to_clipboard(ClipboardItem::new_string(clip));
        }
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
        let mut sources = PaletteSources::collect(
            &self.controller,
            self.controller.store(),
            &self.notes_store,
            self.config_manager.config(),
            detect_omarchy_default_agent(),
            connected_agents,
        );
        sources.match_local_bodies(&query, &self.controller);
        build_palette_results(&query, &sources)
    }

    pub(crate) fn step_palette_selection(&mut self, reverse: bool, cx: &mut Context<Self>) {
        let count = self.palette_items(cx).len();
        self.chrome.step_palette(reverse, count);
        cx.notify();
    }

    pub(crate) fn open_page_in_new_tab(
        &mut self,
        page: Page,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    pub(crate) fn open_page_in_background_tab(
        &mut self,
        page: Page,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.chrome.overlay = None;
        self.address_editing = false;
        let opener = self.controller.active_tab_id();
        if let Ok((_, effects)) = self.controller.open_new_tab(page, opener, false) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.controller.save_session_snapshot();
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

    pub(crate) fn execute_palette_command(
        &mut self,
        cmd_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(name) = cmd_id.strip_prefix("user.") {
            self.run_user_command(name, window, cx);
            return;
        }
        match cmd_id {
            "page.typeface" => self.cycle_typeface(window, cx),
            "styler.toggle" => self.toggle_styler(window, cx),
            "reader.refresh" => self.refresh_reader(window, cx),
            "palette.address" => self.begin_address_edit(window, cx),
            "palette.open" => self.open_command_palette(false, window, cx),
            "palette.commands" => self.open_palette_with_prefix("> ", window, cx),
            "tab.focus_next" | "cli.next_tab" => self.step_rail_tab(true, window, cx),
            "tab.focus_prev" | "cli.prev_tab" => self.step_rail_tab(false, window, cx),
            "tab.mru_cycle" => self.step_mru(true, window, cx),
            "tab.mru_cycle_prev" => self.step_mru(false, window, cx),
            "tab.reopen" => self.reopen_closed_tab(window, cx),
            "tab.stop" => self.stop_active_tab(window, cx),
            "tab.attach" => {
                if let Some(id) = self.controller.active_tab_id() {
                    self.move_tab_to_other_window(id, window, cx);
                }
            }
            "tab.split" | "tab.open_beside" => self.split_command(None, window, cx),
            "tab.focus_pane_next" | "tab.focus_pane_prev" => {
                if let Some(split) = self.controller.active_split() {
                    let pane = if split.focused == SplitPane::Primary {
                        SplitPane::Secondary
                    } else {
                        SplitPane::Primary
                    };
                    if let Ok(fx) = self.controller.focus_split_pane(pane) {
                        self.apply_engine_effects(fx, window, cx);
                        self.sync_active_native_page(window, cx);
                        self.controller.save_session_snapshot();
                        cx.notify();
                    }
                }
            }
            "workspace.prev" | "workspace.next" => {
                let entries = self.controller.workspace_items();
                if let Some(i) = entries.iter().position(|w| w.is_active) {
                    let delta = if cmd_id == "workspace.next" {
                        1
                    } else {
                        entries.len() - 1
                    };
                    self.switch_workspace(entries[(i + delta) % entries.len()].index, window, cx);
                }
            }
            "window.fullscreen_toggle" => self.toggle_fullscreen(window, cx),
            "focus.cycle_region" => self.cycle_focus(false, window, cx),
            "focus.cycle_region_prev" => self.cycle_focus(true, window, cx),
            "details.toggle" => self.open_overlay(OverlayKind::Dialog, window, cx),
            "tab.copy_url" | "page.copy_address" => self.copy_active_address(cx),
            "reader.toggle" => self.toggle_reader_mode(window, cx),
            "reader.view" => self.toggle_reader_view_mode(window, cx),
            "page.copy_markdown" => self.copy_active_markdown(cx),
            "panel.open_note" | "note.open" | "panel.open:note" => {
                self.open_right_panel_tab(PanelTab::Note, window, cx);
            }
            "note.append_selection" => self.append_selection_to_note(window, cx),
            "panel.open_agent" | "panel.open:agent" => {
                self.open_right_panel_tab(PanelTab::Agent, window, cx)
            }
            "panel.open:read" | "reading_list.open" => {
                self.open_right_panel_tab(PanelTab::Read, window, cx);
            }
            "panel.open:saved" => self.open_right_panel_tab(PanelTab::Saved, window, cx),
            "panel.open:about" => self.open_right_panel_tab(PanelTab::About, window, cx),
            "panel.toggle" => self.toggle_right_panel(window, cx),
            "panel.toggle_maximize" | "panel.maximize" | "panel.restore" => {
                self.toggle_right_panel_maximize(window, cx)
            }
            "reading_list.save" => self.save_active_to_reading_list(false, window, cx),
            "bookmark.toggle" | "bookmark.add" => self.toggle_bookmark_active(cx),
            "archive.open" | "archive.visited" => {
                self.open_archive_at_scope(ArchiveScope::Visited, window, cx)
            }
            "archive.downloads" => self.open_archive_at_scope(ArchiveScope::Downloads, window, cx),
            "overview.toggle" => self.open_overlay(OverlayKind::TabOverview, window, cx),
            "shortcuts.guide" => self.open_overlay(OverlayKind::ShortcutGuide, window, cx),
            "settings.open" => self.open_overlay(OverlayKind::Settings, window, cx),
            "workspace.switcher" | "workspace.switch" => {
                self.open_overlay(OverlayKind::WorkspaceDropdown, window, cx)
            }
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
            "tab.unsplit" | "split.close" => self.unsplit_active_view(window, cx),
            "tab.swap_panes" | "split.swap" => self.swap_split_panes(cx),
            "tab.flip_split" | "split.flip" => self.flip_split_axis(cx),
            "devtools.toggle" => self.toggle_devtools(window, cx),
            "devtools.picker" => self.toggle_inspect_picker(window, cx),
            "page.find" => self.open_find_in_page(window, cx),
            "page.view_source" => self.open_active_view_source(window, cx),
            "page.print_pdf" => self.print_active_page_to_pdf(window, cx),
            "window.new" | "window.open" => self.open_new_browser_window(None, cx),
            "tab.undo_move" => self.undo_move(window, cx),
            "tab.detach" => {
                if let Some(tid) = self.controller.active_tab_id() {
                    self.detach_tab_to_new_window(tid, window, cx);
                }
            }
            "peek.open" => self.open_peek_window(None, cx),
            "tab.pip" | "pip.toggle" => self.toggle_floating_tab(window, cx),
            "route.always_here" => self.toggle_site_routing_rule_for_active(window, cx),
            "rail.toggle" => self.toggle_rail(window, cx),
            "pin.toggle" | "pin.add" => self.toggle_pin_active(cx),
            "tab.open" => self.open_new_tab(window, cx),
            "tab.close" => self.close_active_tab(window, cx),
            "tab.reload" => self.reload_active_tab(window, cx),
            "tab.back" => self.navigate_back(window, cx),
            "tab.forward" => self.navigate_forward(window, cx),
            "tab.mute" | "media.mute" => self.toggle_active_tab_mute(cx),
            "vault.autofill" => self.open_vault_picker(window, cx),
            "tab.lend" | "supervision.lend_tab" => {
                self.open_lend_tab_modal_for_active(None, window, cx)
            }
            "supervision.review_access" => self.review_access(window, cx),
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
            "bookmarks.undo_import" => self.undo_bookmark_import(window, cx),
            "bookmarks.import_html" | "bookmark.import" => {
                self.import_bookmarks_html_default(window, cx);
            }
            "bookmarks.export_html" | "bookmark.export" => {
                self.export_bookmarks_html_default(window, cx);
            }
            "config.reload" => self.reload_lua_config(window, cx),
            "updates.check" => self.check_updates(cx),
            "window.quit_all" => self.quit_and_save(window, cx),
            "updates.open" => {
                self.open_page_in_new_tab(Page::from_stored_url(updates::RELEASES), window, cx);
            }
            "passkey.check_phone" => self.check_phone_passkeys(None, cx),
            other => {
                self.show_toast(
                    format!("Action `{other}` is unavailable in this window"),
                    window,
                    cx,
                );
            }
        }
    }

    pub(crate) fn apply_live_config_effects(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cfg = self.config_manager.config().clone();
        self.sync_page_styles(cx);
        if let Some(owner) = cx.try_global::<Session>() {
            owner.retention(cfg.history.days);
        }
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
        if !self.window_mode.is_ephemeral()
            && let Some(store) = self.controller.store()
        {
            let mut sync = self.sync_manager.borrow_mut();
            sync.reload_config(cfg.sync.clone(), &sync_data_dir);
            sync.track_library(store);
        }
        self.mpris.update_config(cfg.media.clone());
        match omasium::site_styles::load(self.config_manager.config_dir()) {
            Ok(rules) => self.send_host_command(HostCommand::SetSiteStyles { rules }),
            Err(e) => self.show_toast(format!("Keeping previous site styles. {e}"), window, cx),
        }
        self.send_host_command(HostCommand::ConfigureDownloads {
            download_dir: expand_tilde(&cfg.downloads.dir).display().to_string(),
            write_origin_xattr: cfg.downloads.write_origin_xattr,
            ask_where: cfg.downloads.ask_where,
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
            if !reader.font_overridden {
                reader.font_family = cfg.reader.font_family;
            }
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
        let sync_snap = self.sync_manager.borrow().snapshot();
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

    pub(crate) fn apply_settings_ui_override(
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
        if self.controller.is_private_workspace_active()
            && self.chrome.archive_scope == ArchiveScope::Visited
        {
            return Vec::new();
        }
        let query = self.archive_filter.read(cx).value();
        let fallback_visits = self.controller.recent_visits(60);
        let fallback_downloads = self.controller.downloads();
        let live_downloads: Vec<_> = self
            .controller
            .live_downloads()
            .into_iter()
            .cloned()
            .collect();
        query_profile_archive(
            self.chrome.archive_scope,
            &query,
            self.controller.store(),
            &self.notes_store,
            &fallback_visits,
            &fallback_downloads,
            &live_downloads,
            Some(self.controller.active_profile_id()),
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
    // Core Shell Navigation, Tabs, Modifiers & 8-Tier Escape Stack
    // -------------------------------------------------------------------------

    pub(crate) fn load_details(&mut self, cx: &mut Context<Self>) {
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

    pub(crate) fn clear_synthetic_surface(&mut self, window: &mut Window) {
        if let Some(mut state) = self.synthetic_surface.take()
            && let Some(token) = state.token.take()
        {
            let _ = window.drop_image(token.image());
        }
    }

    pub(crate) fn sync_active_native_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    pub(crate) fn focus_address(
        &mut self,
        _: &FocusAddress,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_address_edit(window, cx);
    }

    pub(crate) fn cancel_held_ctrl_hints(&mut self, cx: &mut Context<Self>) {
        self.ctrl_hint_task = None;
        if self.held_ctrl.cancel_or_hide() {
            cx.notify();
        }
    }

    pub(crate) fn handle_modifiers_changed(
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

        if self.active_view().is_some() && !self.is_active_tab_in_reader() {
            self.page_input
                .update(cx, |p, _| p.handle_modifiers_changed(m, window));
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
    pub(crate) fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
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

    pub(crate) fn quit_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
            self.exit_reader_mode(window, cx);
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
            self.exit_reader_mode(window, cx);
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
            self.exit_reader_mode(window, cx);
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

    pub(crate) fn activate_rail_slot(
        &mut self,
        slot: usize,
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
        if let Ok(effects) = self.controller.activate_rail_slot(slot) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.sync_note_editor_for_active_tab(window, cx);
        self.controller.save_session_snapshot();
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn step_rail_tab(
        &mut self,
        forward: bool,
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
        if let Ok(effects) = self.controller.step_rail_tab(forward) {
            self.apply_engine_effects(effects, window, cx);
        }
        self.sync_active_native_page(window, cx);
        self.sync_note_editor_for_active_tab(window, cx);
        self.controller.save_session_snapshot();
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn step_mru(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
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
        self.agent_controlled_tabs.remove(&tab_id);
        self.reader_snapshots.cancel_reader_for_tab(tab_id);
        if let Some(removed) = self.reader_tabs.remove(&tab_id)
            && let Some(req_id) = removed.pending_request_id
        {
            self.reader_snapshot_timeouts.remove(&req_id);
        }
        if let Some(vid) = self.controller.tab(tab_id).and_then(|t| t.view_id) {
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

    pub(crate) fn close_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(active_id) = self.controller.active_tab_id() {
            self.close_tab_by_id(active_id, window, cx);
        } else {
            self.quit_window(window, cx);
        }
    }

    pub(crate) fn reopen_closed_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        self.presentation.private.clear();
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
            self.controller.save_session_snapshot();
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

    pub(crate) fn render_tab_viewport(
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

    pub(crate) fn render_split_pane_chrome(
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

    pub(crate) fn render_split_viewport(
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

    pub(crate) fn open_devtools_for_view(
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
            dt.agent_picker_document = None;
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

    pub(crate) fn render_with_devtools_drawer(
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

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_external_protocol_requested(
        &mut self,
        view_id: ViewId,
        origin: String,
        scheme: String,
        url: String,
        user_gesture: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(validated_scheme) = omasium::extract_external_protocol_scheme(&url) else {
            return;
        };
        if !validated_scheme.eq_ignore_ascii_case(&scheme) {
            return;
        }
        let (profile_id, profile_name, is_private) = self.controller.profile_info_for_view(view_id);
        let perm_key = external_protocol_permission_key(&validated_scheme);
        let saved = if is_private {
            None
        } else {
            self.controller
                .site_permission_for_view(view_id, &origin, &perm_key)
        };
        if matches!(saved, Some(omasium_store::SitePermissionDecision::Deny)) {
            return;
        }
        let auto_allow = matches!(saved, Some(omasium_store::SitePermissionDecision::Allow));
        let scheme_lookup = validated_scheme.clone();
        cx.spawn_in(window, async move |this, cx| {
            let handler = cx
                .background_executor()
                .spawn(async move { resolve_external_protocol_handler(&scheme_lookup) })
                .await;
            let Some(handler) = handler else {
                if user_gesture {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.show_toast(
                            format!("No application registered for {validated_scheme}:// links"),
                            window,
                            cx,
                        );
                    });
                }
                return;
            };
            if auto_allow {
                let launch_url = url.clone();
                let launch_res = cx
                    .background_executor()
                    .spawn(async move { launch_external_protocol_url(&launch_url) })
                    .await;
                let _ = this.update_in(cx, |this, window, cx| match launch_res {
                    Ok(()) => this.show_toast(format!("Opened {}", handler.app_name), window, cx),
                    Err(err) => this.show_toast(err, window, cx),
                });
                return;
            }
            let _ = this.update_in(cx, |this, _window, cx| {
                let prompt_id = this.next_external_protocol_prompt_id;
                this.next_external_protocol_prompt_id =
                    this.next_external_protocol_prompt_id.wrapping_add(1).max(1);
                this.pending_external_protocols
                    .retain(|p| !(p.view_id == view_id && p.scheme == validated_scheme));
                this.pending_external_protocols
                    .push(PendingExternalProtocolPrompt {
                        prompt_id,
                        view_id,
                        profile_id,
                        profile_name,
                        origin,
                        scheme: validated_scheme,
                        url,
                        app_name: handler.app_name,
                        desktop_id: handler.desktop_id,
                        is_private,
                    });
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn resolve_external_protocol_prompt(
        &mut self,
        prompt_id: u64,
        allow: bool,
        persist: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pos) = self
            .pending_external_protocols
            .iter()
            .position(|p| p.prompt_id == prompt_id)
        else {
            return;
        };
        let prompt = self.pending_external_protocols.remove(pos);
        if allow {
            if persist && !prompt.is_private {
                let perm_key = external_protocol_permission_key(&prompt.scheme);
                self.controller.record_site_permission(
                    &prompt.profile_id,
                    &prompt.origin,
                    &perm_key,
                    omasium_store::SitePermissionDecision::Allow,
                    prompt.is_private,
                );
            }
            let launch_url = prompt.url;
            let app_name = prompt.app_name;
            cx.spawn_in(window, async move |this, cx| {
                let launch_res = cx
                    .background_executor()
                    .spawn(async move { launch_external_protocol_url(&launch_url) })
                    .await;
                let _ = this.update_in(cx, |this, window, cx| match launch_res {
                    Ok(()) => this.show_toast(format!("Opened {app_name}"), window, cx),
                    Err(err) => this.show_toast(err, window, cx),
                });
            })
            .detach();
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut undo = None;
        if let RailDragItem::Tab { tab_id, source, .. } = item {
            if *source != self.controller.window_id() {
                self.drop_between_windows(
                    *tab_id,
                    *source,
                    self.controller.window_id(),
                    target,
                    cx,
                );
                return;
            }
            undo = self.return_slot(*tab_id);
        }
        let result = match item {
            RailDragItem::Tab { tab_id, .. } => {
                self.controller.handle_rail_tab_drop(*tab_id, target)
            }
            RailDragItem::Pin { pin_id, .. } => {
                self.controller.handle_rail_pin_drop(*pin_id, target)
            }
        };
        if let Ok(effects) = result {
            self.remember_local(undo, cx);
            self.apply_engine_effects(effects, window, cx);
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
                self.config_manager.register_profile(&chosen);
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
                self.sync_manager
                    .borrow_mut()
                    .record_bookmark_upsert(&rec, now_ms);
            }
        } else if let Some(id) = prev_bm_id {
            self.sync_manager
                .borrow_mut()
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
        self.site_preview = if kind == OverlayKind::Dialog {
            self.preview_site()
        } else {
            None
        };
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
        self.site_preview = None;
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
            self.access.pending = None;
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

    pub(crate) fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_held_ctrl_hints(cx);
        self.chrome.fullscreen = !self.chrome.fullscreen;
        self.chrome.fullscreen_bar_revealed = false;
        self.suspend_page_interaction(window, cx);
        if window.is_fullscreen() != self.chrome.fullscreen {
            window.toggle_fullscreen();
        }
        cx.notify();
    }

    pub(crate) fn details(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &App,
    ) -> impl IntoElement + use<> {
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
            || "Unavailable · no GPU surface registry".to_string(),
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
                        "sync-fd via off-UI poll"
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
            ("Rune", renderer),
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

    pub(crate) fn render_surface_test_viewport(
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

        let mut counters_text = String::from("No GPU surface registry");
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
                state.error = Some("GPU surface registry unavailable".into());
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
                                        .child("Overlay Above GPU Surface"),
                                )
                                .child(div().text_color(rgb(theme.secondary)).child(counters_text)),
                        )
                    }),
            )
            .into_any_element()
    }

    pub(crate) fn render_native_start_or_about(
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
            .when(*page == Page::Start && !is_private, |content| {
                content.child(div().id("start-import").role(Role::Button)
                    .aria_label("Import bookmarks").focusable().tab_stop(true)
                    .focus_visible(|s| s.underline()).mt(px(12.)).cursor_pointer()
                    .text_color(rgb(theme.accent)).hover(|s| s.underline())
                    .on_click(cx.listener(|this, _, window, cx| this.import_bookmarks_html_default(window, cx)))
                    .child("Import bookmarks…"))
            })
            .when(*page == Page::About && engine::installed(), |content| {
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
        self.reconcile_approval(window, cx);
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

        if let Some(dump_req) = cx.try_global::<DumpChromeTreeRequest>().cloned() {
            cx.remove_global::<DumpChromeTreeRequest>();
            let out_path = dump_req.0;
            let weak_shell = cx.entity().downgrade();
            window.on_next_frame(move |window, cx| {
                if let Some(entity) = weak_shell.upgrade() {
                    let snapshot = entity.update(cx, |shell, cx| {
                        chrome_tree::capture_chrome_tree(shell, window, cx, true)
                    });
                    if let Ok(json) = serde_json::to_string_pretty(&snapshot) {
                        if let Some(path) = out_path {
                            if let Err(err) = std::fs::write(&path, format!("{json}\n")) {
                                eprintln!(
                                    "omasium: failed writing chrome tree to {}: {err}",
                                    path.display()
                                );
                            }
                        } else {
                            println!("{json}");
                        }
                    }
                }
                cx.quit();
            });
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
        let active_external_protocol_prompt = self.controller.active_view_id().and_then(|vid| {
            self.pending_external_protocols
                .iter()
                .find(|p| p.view_id == vid)
                .cloned()
        });
        let ext_proto_top_offset = if active_permission_prompt.is_some() {
            132.
        } else {
            12.
        };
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
            .when_some(active_external_protocol_prompt, |wrap, prompt| {
                wrap.child(render_external_protocol_prompt_card(
                    &prompt,
                    ext_proto_top_offset,
                    &theme,
                    cx,
                ))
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
                    // Cached paints omit AccessKit nodes on subsequent frames.
                    if window.is_a11y_active() {
                        return row.child(self.left_rail_view.clone());
                    }
                    row.child(
                        self.left_rail_view.clone().cached(
                            StyleRefinement::default()
                                .w(px(layout.effective_rail_width))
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
                    // Cached paints omit AccessKit nodes on subsequent frames.
                    if window.is_a11y_active() {
                        return row.child(self.right_panel_view.clone());
                    }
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
                        layout.effective_rail_width,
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
                if let Some((start_x, start_width)) = this.rail_resize_drag {
                    let delta = f32::from(event.position.x) - start_x;
                    this.rail_width = clamp_rail_width(start_width + delta);
                    cx.notify();
                } else if let Some((start_x, start_width)) = this.right_panel.resize_drag {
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
                    this.finish_left_rail_resize(window, cx);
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
                if kind == OverlayKind::TrustModal
                    && key.key == "a"
                    && key.modifiers == Modifiers::alt()
                    && this.permission_description().is_some()
                {
                    this.remember_agent(window, cx);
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
            .on_action(
                cx.listener(|this, _: &TogglePip, window, cx| this.toggle_floating_tab(window, cx)),
            )
            .when(
                matches!(self.window_mode, WindowMode::Peek | WindowMode::App),
                |root| {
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
                },
            )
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
                    // Cached paints omit AccessKit nodes on subsequent frames.
                    if window.is_a11y_active() {
                        return root.child(self.topbar_view.clone());
                    }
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

pub(crate) fn format_date_prefix(wall_ms: u64) -> String {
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
    look::install();
    let usage = "Usage: omasium [--safe-mode | --recovery | --list-backups | --backup-profile | --restore-backup=ID | --list-recovery | --recover-session[=WINDOW_ID,...] | --fresh-session] [--software | --accelerated] [--peek | --pip | --app=<url> [--profile=<name>]] [--dump-chrome-tree[=<path>]] [URL | omasium://journal/ | omasium://draft/ | omasium://geometry/ | omasium://controls/ | omasium://start | omasium://about | omasium://surface-test | --check-updates | --check-engine | --check-fixture | --check-frames | --check-surface]";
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
    let mut app_url = None;
    if raw_args.len() == 1 && raw_args[0] == "--check-updates" {
        match updates::check() {
            Ok(msg) => println!("{msg} {}", updates::RELEASES),
            Err(msg) => {
                eprintln!("omasium: {msg}");
                std::process::exit(1);
            }
        }
        return;
    }
    if raw_args.len() == 1 && raw_args[0] == "--list-recovery" {
        if let Err(err) = shell::cef_engine::default_store_path()
            .ok_or_else(|| "No session database path".to_owned())
            .and_then(|path| session::list_recovery(&path))
        {
            eprintln!("omasium: {err}");
            std::process::exit(1);
        }
        return;
    }
    if raw_args.len() == 1 && raw_args[0] == "--safe-mode" {
        match recovery::safe_mode() {
            Ok(status) => std::process::exit(status.code().unwrap_or(1)),
            Err(err) => {
                eprintln!("omasium: cannot launch safe mode: {err}");
                std::process::exit(1);
            }
        }
    }
    if raw_args.len() == 1
        && let Some(arg) = raw_args[0].to_str()
        && (matches!(arg, "--backup-profile" | "--list-backups")
            || arg.starts_with("--restore-backup="))
    {
        if let Err(err) = profile_backup::command(arg) {
            eprintln!("omasium: {err}");
            std::process::exit(1);
        }
        return;
    }
    let picker = raw_args.len() == 1 && raw_args[0] == "--recovery";
    let mut startup = Startup::Normal;
    let mut profile = None;
    let mut dump_chrome_tree: Option<Option<std::path::PathBuf>> = None;
    for arg in raw_args {
        if picker {
            break;
        }
        if arg == "--version" || arg == "-V" {
            println!("omasium {}", env!("CARGO_PKG_VERSION"));
            return;
        } else if arg == "--help" || arg == "-h" {
            println!("{usage}");
            return;
        } else if arg == "--recover-session"
            || arg == "--fresh-session"
            || arg
                .to_str()
                .is_some_and(|s| s.starts_with("--recover-session="))
        {
            if startup != Startup::Normal {
                eprintln!("{usage}");
                std::process::exit(2);
            }
            startup = if arg == "--fresh-session" {
                Startup::Fresh
            } else if let Some(ids) = arg
                .to_str()
                .and_then(|s| s.strip_prefix("--recover-session="))
            {
                Startup::selected(ids).unwrap_or_else(|err| {
                    eprintln!("omasium: {err}");
                    std::process::exit(2);
                })
            } else {
                Startup::RecoverAll
            };
        } else if arg == "--accelerated" {
            render_preference = RenderPreference::Accelerated;
        } else if arg == "--software" {
            render_preference = RenderPreference::Software;
        } else if arg == "--dump-chrome-tree" {
            dump_chrome_tree = Some(None);
        } else if let Some(path) = arg
            .to_str()
            .and_then(|s| s.strip_prefix("--dump-chrome-tree="))
        {
            if path.trim().is_empty() {
                eprintln!("omasium: --dump-chrome-tree=<path> requires a non-empty path");
                std::process::exit(2);
            }
            dump_chrome_tree = Some(Some(std::path::PathBuf::from(path)));
        } else if let Some(raw) = arg.to_str().and_then(|s| s.strip_prefix("--app=")) {
            app_url = Some(raw.to_owned());
        } else if let Some(name) = arg.to_str().and_then(|s| s.strip_prefix("--profile=")) {
            profile = Some(name.to_owned());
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
    if startup != Startup::Normal
        && (app_url.is_some()
            || !positional.is_empty()
            || window_mode != WindowMode::Browser
            || preview_passkey.is_some())
    {
        eprintln!("Use one session option on its own with the browser closed");
        std::process::exit(2);
    }
    let app_launch = if let Some(url) = app_url {
        if !positional.is_empty() || window_mode != WindowMode::Browser || preview_passkey.is_some()
        {
            eprintln!("{usage}");
            std::process::exit(2);
        }
        let launch = WebAppLaunch::resolve(&url, profile.as_deref().unwrap_or("Main"))
            .unwrap_or_else(|err| {
                eprintln!("omasium: {err}");
                std::process::exit(2);
            });
        window_mode = WindowMode::App;
        positional.push(url.into());
        Some(launch)
    } else if profile.is_some() {
        eprintln!("omasium: --profile requires --app");
        std::process::exit(2);
    } else {
        None
    };
    let resolve_launch = |raw: &str| {
        let mut config = ConfigManager::new(ConfigManager::resolve_user_config_dir());
        config.load_initial();
        Page::resolve_with_search(raw, &config.config().browsing.search_url)
    };
    let (pages, allow_restore) = match positional.as_slice() {
        [] => (vec![Page::Start], preview_passkey.is_none()),
        [arg] if arg == "--check-engine" || arg == "--check-fixture" => {
            if let Err(error) = engine::check(arg == "--check-fixture") {
                eprintln!("omasium: {error}");
                std::process::exit(1);
            }
            return;
        }
        [arg] if arg == "--check-surface" => {
            let report = omasium::surface_check::run_surface_check();
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_default()
            );
            return;
        }
        [address] => {
            let Some(page) = address
                .to_str()
                .filter(|s| !s.starts_with('-'))
                .and_then(resolve_launch)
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
    if !picker
        && startup == Startup::Normal
        && (!positional.is_empty() || window_mode == WindowMode::Browser)
        && preview_passkey.is_none()
        && dump_chrome_tree.is_none()
    {
        let forward_urls: Vec<String> = pages.iter().map(|p| p.address().to_owned()).collect();
        let sock = shell::broker_bridge::resolve_broker_socket_path();
        let action = match window_mode {
            WindowMode::Browser if positional.is_empty() => "window.open",
            WindowMode::Browser => "tab.open",
            WindowMode::Peek => "peek.open",
            WindowMode::Pip => "pip.open",
            WindowMode::App => "app.open",
        };
        if shell::broker_bridge::try_forward_urls_to_running_instance(
            &sock,
            &forward_urls,
            action,
            profile.as_deref(),
        ) {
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
            if let Err(err) = profile_backup::install(cx) {
                eprintln!("omasium: cannot prepare profile: {err}. Try --safe-mode for an isolated window.");
                std::process::exit(1);
            }
            gpui_base::init(cx);
            if let Some(out_path) = dump_chrome_tree {
                cx.set_global(DumpChromeTreeRequest(out_path));
            }
            theme::init(cx);
            confirmation::install(cx);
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
            commands::install(cx);
            cx.on_window_closed(|cx, id| {
                if let Some(session) = cx.try_global::<Session>() {
                    session.close(id.as_u64());
                }
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            cx.on_app_quit(|cx| {
                let session = cx.try_global::<Session>().cloned();
                // Every window has flushed its last state by the time this is polled.
                async move {
                    if let Some(session) = session {
                        session.end();
                    }
                }
            })
            .detach();

            if picker {
                recovery::show(render_preference, cx);
                return;
            }
            let primary = if window_mode == WindowMode::Browser && preview_passkey.is_none() {
                start_session(startup, render_preference, cx)
            } else {
                None
            };
            open_omasium_window(
                page,
                extra_pages,
                None,
                allow_restore,
                render_preference,
                preview_passkey,
                window_mode,
                primary,
                Completion {
                    app: app_launch,
                    ..Default::default()
                },
                cx,
            );
        });
    engine::finish();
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
    pub(crate) fn new(cx: &App) -> Self {
        let id = NEXT_WINDOW_PRIVATE_STEP_ID.fetch_add(1, Ordering::Relaxed);
        let sync = cx.try_global::<AppBroker>().and_then(|broker| {
            broker
                .private_step_flag
                .as_ref()
                .map(|flag| (Arc::clone(&broker.private_step_windows), Arc::clone(flag)))
        });
        Self { id, sync }
    }

    pub(crate) fn set_active(&self, active: bool) {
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

mod chrome_tree;
mod web_app;
use web_app::WebAppLaunch;

#[derive(Clone, Debug)]
struct DumpChromeTreeRequest(Option<std::path::PathBuf>);
impl gpui::Global for DumpChromeTreeRequest {}
mod updates;
mod window_dispatch;
mod window_moves;
use window_dispatch::dispatch as dispatch_broker_envelope_to_open_window;
use window_moves::Completion;

/// Process-wide registry of open `Shell` entities paired with their `gpui_base::Root`
/// window handles so same-process Peek promotion and cross-window coordination resolve
/// live Browser windows directly without downcasting `Root` to `Shell`.
#[derive(Default)]
pub(crate) struct OpenBrowserWindows {
    pub(crate) entries: Vec<(gpui::WindowHandle<gpui_base::Root>, WeakEntity<Shell>)>,
}

impl gpui::Global for OpenBrowserWindows {}

struct SharedSync(std::rc::Rc<std::cell::RefCell<LiveSyncManager>>);
impl gpui::Global for SharedSync {}

fn start_session(
    startup: Startup,
    render_preference: RenderPreference,
    cx: &mut App,
) -> Option<omasium_store::SessionSnapshot> {
    let path = shell::cef_engine::default_store_path()?;
    let profiles = if path.exists() {
        open_default_store()
            .and_then(|store| store.load_profiles().ok())
            .unwrap_or_default()
    } else {
        vec![]
    };
    let mut config = ConfigManager::new(ConfigManager::resolve_user_config_dir())
        .with_known_profiles(profiles.into_iter().map(|p| p.name));
    config.load_initial();
    let cfg = config.config();
    let explicit = startup != Startup::Normal;
    let (session, groups) =
        match Session::open(&path, cfg.browsing.restore_tabs, cfg.history.days, startup) {
            Ok(result) => result,
            Err(err) if explicit => {
                eprintln!("omasium: cannot recover session: {err}");
                std::process::exit(1);
            }
            Err(err) => {
                eprintln!("omasium: session writes disabled: {err}");
                return None;
            }
        };
    cx.set_global(session);
    let mut groups = groups.into_iter();
    let primary = groups.next();
    for snapshot in groups {
        open_omasium_window(
            Page::Start,
            Vec::new(),
            None,
            true,
            render_preference,
            None,
            WindowMode::Browser,
            Some(snapshot),
            Completion::default(),
            cx,
        );
    }
    primary
}

#[allow(clippy::too_many_arguments)]
fn open_omasium_window(
    page: Page,
    extra_pages: Vec<Page>,
    detached_transfer: Option<(DetachedTabTransfer, Option<DetachedSurfaceSnapshot>)>,
    allow_restore: bool,
    render_preference: RenderPreference,
    preview_passkey: Option<PasskeyPreviewStage>,
    window_mode: WindowMode,
    snapshot: Option<omasium_store::SessionSnapshot>,
    completion: Completion,
    cx: &mut App,
) {
    if matches!(window_mode, WindowMode::Browser | WindowMode::App) {
        ensure_app_broker_started(cx);
    }
    let app_launch = completion.app.clone();
    let options = WindowOptions {
        app_id: Some(
            app_launch
                .as_ref()
                .map_or_else(|| window_mode.app_id().into(), |app| app.id.clone()),
        ),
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
    let rollback = detached_transfer.clone();
    let restore = session::RestoreGuard::new(snapshot.is_some(), cx);
    let opening = cx.open_window(options, move |window, cx| {
        restore.built();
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
                app_launch,
                snapshot,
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
    cx.spawn(async move |cx| {
        let handle = opening
            .await
            .inspect_err(|error| eprintln!("omasium: cannot open window: {error:#}"))
            .ok();
        cx.update(|cx| completion.finish(handle, rollback, cx));
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    pub(crate) fn addresses_resolve_local_pages_web_urls_and_search_while_blocking_unsafe_schemes()
    {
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
                "https://duckduckgo.com/?q=google".into()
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
    pub(crate) fn format_date_prefix_formats_utc_epoch_days_accurately() {
        // 2026-12-17 00:00:00 UTC -> 20804 days * 86_400_000 ms
        assert_eq!(format_date_prefix(0), "1970-01-01");
        assert_eq!(format_date_prefix(1_797_465_600_000), "2026-12-17");
    }
}

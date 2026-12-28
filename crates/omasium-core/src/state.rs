//! Central pure-Rust [`BrowserState`] state machine integrating profiles,
//! workspaces, windows, ordered/MRU tabs, pins, Pinned Folders, Global Pins,
//! bounded 2-pane splits, cross-window detach/re-attach, Quick Stash with
//! atomic undo, and the tiered `T0`–`T5` RAM lifecycle controller.

use crate::clock::{Clock, SystemClock};
use crate::error::CoreError;
use crate::id::{
    BatchId, FolderId, PinId, ProfileId, SplitPairId, TabId, UlidGenerator, WindowId, WorkspaceId,
};
use crate::lifecycle::{
    HibernateRecord, LifecycleTickReport, MemoryPolicy, PendingLifecycleOp, ProtectionReason,
    TabLifecycleState, TabLifecycleTier,
};
use crate::organization::{
    BatchOutcome, CleanupPolicy, ColdFolderRestoreResult, ColdFolderRestoreSpec,
    DEFAULT_GLOBAL_PINS_MAX, Folder, FolderKind, GlobalPin, InverseOrgOp, MAX_FOLDER_DEPTH,
    OrgBatchStep, OrgOp, OrgScope, OrgTransaction, Pin, StashOutcome, StashedTabRestore,
};
use crate::profile::{
    DEFAULT_PROFILE_NAME, DesktopMapping, Profile, ProfileKind, ProjectLink, Workspace,
};
use crate::split::{
    AttachMode, ContentSlot, DEFAULT_SPLIT_RATIO, MAX_SPLIT_RATIO, MIN_SPLIT_RATIO, SplitAxis,
    SplitOptions, SplitPair, SplitPane, clamp_split_ratio,
};
use crate::tab::Tab;
use crate::window::{MruCycleState, RailEntry, Window, WindowKind};
use omasium_engine::{
    CloseMode, ContextId, ContextKind, ContextSpec, CreateViewSpec, DocumentId, Engine,
    EngineError, EngineEvent, NavigationCommit, TabLifecycleOp, ViewId, ViewportGeometry,
    WebLifecycleState,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

/// Global configuration knobs consumed by [`BrowserState`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserConfig {
    pub global_pins_max: usize,
    pub memory: MemoryPolicy,
    pub cleanup: CleanupPolicy,
    pub default_split_axis: SplitAxis,
    pub default_split_ratio: f32,
    pub detached_fold_rail: bool,
    pub max_undo_batches: usize,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            global_pins_max: DEFAULT_GLOBAL_PINS_MAX,
            memory: MemoryPolicy::default(),
            cleanup: CleanupPolicy::default(),
            default_split_axis: SplitAxis::Horizontal,
            default_split_ratio: DEFAULT_SPLIT_RATIO,
            detached_fold_rail: true,
            max_undo_batches: 64,
        }
    }
}

/// Options for opening a new tab via [`BrowserState::open_tab`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenTabOptions {
    pub opener_tab_id: Option<TabId>,
    pub profile_override: Option<ProfileId>,
    pub activate: bool,
    pub title: Option<String>,
    /// When `true` (and `activate == false`), creates a `T5: Cold` tab without
    /// allocating an engine view.
    pub cold: bool,
}

impl Default for OpenTabOptions {
    fn default() -> Self {
        Self {
            opener_tab_id: None,
            profile_override: None,
            activate: true,
            title: None,
            cold: false,
        }
    }
}

struct ExecutedStash {
    folder_id: FolderId,
    stashed_tabs: Vec<TabId>,
    skipped_protected: Vec<(TabId, Vec<ProtectionReason>)>,
}

/// Summary returned by [`BrowserState::process_engine_events`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventProcessReport {
    pub applied_commits: Vec<(TabId, DocumentId)>,
    pub ignored_stale_events: usize,
    pub frozen_tabs: Vec<TabId>,
    pub hibernated_tabs: Vec<TabId>,
    pub aborted_hibernations: Vec<TabId>,
    pub crashed_tabs: Vec<TabId>,
    pub compensating_thaws: Vec<TabId>,
    pub reopened_after_close: Vec<TabId>,
}

/// Pure-Rust, headless-testable browser state machine.
#[derive(Clone, Debug)]
pub struct BrowserState {
    clock: Arc<dyn Clock>,
    ulids: UlidGenerator,
    config: BrowserConfig,
    default_profile_id: ProfileId,
    profiles: BTreeMap<ProfileId, Profile>,
    profile_order: Vec<ProfileId>,
    workspaces: BTreeMap<WorkspaceId, Workspace>,
    workspace_order: Vec<WorkspaceId>,
    windows: BTreeMap<WindowId, Window>,
    window_order: Vec<WindowId>,
    focused_window_id: Option<WindowId>,
    tabs: BTreeMap<TabId, Tab>,
    split_pairs: BTreeMap<SplitPairId, SplitPair>,
    folders: BTreeMap<FolderId, Folder>,
    top_level_folders: BTreeMap<OrgScope, Vec<FolderId>>,
    pins: BTreeMap<PinId, Pin>,
    top_level_pins: BTreeMap<OrgScope, Vec<PinId>>,
    global_pins: Vec<GlobalPin>,
    profile_contexts: BTreeMap<ProfileId, ContextId>,
    view_to_tab: BTreeMap<ViewId, TabId>,
    undo_stack: Vec<OrgTransaction>,
}

impl BrowserState {
    /// Construct a new [`BrowserState`] backed by [`SystemClock`] and default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(Arc::new(SystemClock::new()))
    }

    /// Construct a new [`BrowserState`] with an injectable [`Clock`] (e.g.
    /// [`crate::FakeClock`]) and default [`BrowserConfig`].
    #[must_use]
    pub fn with_clock(clock: Arc<dyn Clock>) -> Self {
        Self::with_clock_and_config(clock, BrowserConfig::default())
    }

    /// Construct a new [`BrowserState`] with an injectable [`Clock`] and explicit
    /// [`BrowserConfig`]. Automatically initializes the default `Main` profile.
    #[must_use]
    pub fn with_clock_and_config(clock: Arc<dyn Clock>, config: BrowserConfig) -> Self {
        Self::with_main_profile(clock, config, None)
    }

    /// Keep persisted profile references valid across restarts. Distinct states
    /// created during one display frame must never allocate the same row IDs.
    pub fn with_main_profile(
        clock: Arc<dyn Clock>,
        config: BrowserConfig,
        main: Option<ProfileId>,
    ) -> Self {
        let mut ulids = UlidGenerator::independent();
        let main_id =
            main.unwrap_or_else(|| ProfileId::from_ulid(ulids.generate(clock.now_wall_ms())));
        let main_profile = Profile {
            id: main_id,
            name: DEFAULT_PROFILE_NAME.to_owned(),
            kind: ProfileKind::Human,
            storage_key: Some("main".to_owned()),
            is_default: true,
        };
        let mut profiles = BTreeMap::new();
        profiles.insert(main_id, main_profile);

        Self {
            clock,
            ulids,
            config,
            default_profile_id: main_id,
            profiles,
            profile_order: vec![main_id],
            workspaces: BTreeMap::new(),
            workspace_order: Vec::new(),
            windows: BTreeMap::new(),
            window_order: Vec::new(),
            focused_window_id: None,
            tabs: BTreeMap::new(),
            split_pairs: BTreeMap::new(),
            folders: BTreeMap::new(),
            top_level_folders: BTreeMap::new(),
            pins: BTreeMap::new(),
            top_level_pins: BTreeMap::new(),
            global_pins: Vec::new(),
            profile_contexts: BTreeMap::new(),
            view_to_tab: BTreeMap::new(),
            undo_stack: Vec::new(),
        }
    }

    // -------------------------------------------------------------------------
    // Configuration & Clock Accessors
    // -------------------------------------------------------------------------

    #[must_use]
    pub fn config(&self) -> &BrowserConfig {
        &self.config
    }

    #[must_use]
    pub fn memory_policy(&self) -> &MemoryPolicy {
        &self.config.memory
    }

    pub fn set_memory_policy(&mut self, policy: MemoryPolicy) {
        self.config.memory = policy;
    }

    #[must_use]
    pub fn cleanup_policy(&self) -> &CleanupPolicy {
        &self.config.cleanup
    }

    pub fn set_cleanup_policy(&mut self, policy: CleanupPolicy) {
        self.config.cleanup = policy;
    }

    #[must_use]
    pub fn now_monotonic(&self) -> Duration {
        self.clock.now_monotonic()
    }

    #[must_use]
    pub fn now_wall_ms(&self) -> u64 {
        self.clock.now_wall_ms()
    }

    fn next_window_id(&mut self) -> WindowId {
        WindowId::from_ulid(self.ulids.generate(self.clock.now_wall_ms()))
    }

    fn next_tab_id(&mut self) -> TabId {
        TabId::from_ulid(self.ulids.generate(self.clock.now_wall_ms()))
    }

    fn next_profile_id(&mut self) -> ProfileId {
        ProfileId::from_ulid(self.ulids.generate(self.clock.now_wall_ms()))
    }

    fn next_workspace_id(&mut self) -> WorkspaceId {
        WorkspaceId::from_ulid(self.ulids.generate(self.clock.now_wall_ms()))
    }

    fn next_pin_id(&mut self) -> PinId {
        PinId::from_ulid(self.ulids.generate(self.clock.now_wall_ms()))
    }

    fn next_folder_id(&mut self) -> FolderId {
        FolderId::from_ulid(self.ulids.generate(self.clock.now_wall_ms()))
    }

    fn next_split_pair_id(&mut self) -> SplitPairId {
        SplitPairId::from_ulid(self.ulids.generate(self.clock.now_wall_ms()))
    }

    fn next_batch_id(&mut self) -> BatchId {
        BatchId::from_ulid(self.ulids.generate(self.clock.now_wall_ms()))
    }

    // -------------------------------------------------------------------------
    // Profiles
    // -------------------------------------------------------------------------

    #[must_use]
    pub const fn default_profile_id(&self) -> ProfileId {
        self.default_profile_id
    }

    #[must_use]
    pub fn profile(&self, id: ProfileId) -> Option<&Profile> {
        self.profiles.get(&id)
    }

    #[must_use]
    pub fn profile_by_name(&self, name: &str) -> Option<&Profile> {
        self.profiles
            .values()
            .find(|p| p.kind == ProfileKind::Human && p.name.eq_ignore_ascii_case(name.trim()))
    }

    #[must_use]
    pub fn profiles(&self) -> Vec<&Profile> {
        self.profile_order
            .iter()
            .filter_map(|id| self.profiles.get(id))
            .collect()
    }

    /// Create a new named persistent human profile (e.g. `Studio`).
    pub fn create_profile(&mut self, name: impl Into<String>) -> Result<ProfileId, CoreError> {
        self.create_profile_with_id(name, None)
    }

    /// Preserve a stable identity on restore or live view transfer.
    pub fn create_profile_with_id(
        &mut self,
        name: impl Into<String>,
        saved: Option<ProfileId>,
    ) -> Result<ProfileId, CoreError> {
        let name = name.into().trim().to_owned();
        if name.is_empty() {
            return Err(CoreError::InvalidName(
                "profile name cannot be empty".into(),
            ));
        }
        if self.profile_by_name(&name).is_some() {
            return Err(CoreError::DuplicateProfileName(name));
        }
        let id = saved.unwrap_or_else(|| self.next_profile_id());
        if self.profiles.contains_key(&id) {
            return Err(CoreError::DuplicateId(id.to_string()));
        }
        let slug = sanitize_storage_key(&name, id);
        self.profiles.insert(
            id,
            Profile {
                id,
                name,
                kind: ProfileKind::Human,
                storage_key: Some(slug),
                is_default: false,
            },
        );
        self.profile_order.push(id);
        Ok(id)
    }

    /// Reuse a renamed profile's original browser storage directory.
    pub fn restore_profile(
        &mut self,
        name: &str,
        id: ProfileId,
        storage_key: Option<&str>,
    ) -> Result<ProfileId, CoreError> {
        let key = storage_key.filter(|key| {
            !key.is_empty()
                && key
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        });
        let profile_id = self.create_profile_with_id(name, Some(id))?;
        if let Some(key) = key
            && let Some(profile) = self.profiles.get_mut(&profile_id)
        {
            profile.storage_key = Some(key.to_owned());
        }
        Ok(profile_id)
    }

    /// Rename a human profile while preserving its stable [`ProfileId`].
    pub fn rename_profile(
        &mut self,
        profile_id: ProfileId,
        new_name: impl Into<String>,
    ) -> Result<(), CoreError> {
        let new_name = new_name.into().trim().to_owned();
        if new_name.is_empty() {
            return Err(CoreError::InvalidName(
                "profile name cannot be empty".into(),
            ));
        }
        if !self.profiles.contains_key(&profile_id) {
            return Err(CoreError::UnknownProfile(profile_id));
        }
        if self
            .profiles
            .values()
            .any(|p| p.id != profile_id && p.name.eq_ignore_ascii_case(&new_name))
        {
            return Err(CoreError::DuplicateProfileName(new_name));
        }
        if let Some(profile) = self.profiles.get_mut(&profile_id) {
            profile.name = new_name;
        }
        Ok(())
    }

    /// Delete a non-default profile only when no open tabs reference it.
    pub fn delete_profile(&mut self, profile_id: ProfileId) -> Result<(), CoreError> {
        let profile = self
            .profiles
            .get(&profile_id)
            .ok_or(CoreError::UnknownProfile(profile_id))?;
        if profile.is_default {
            return Err(CoreError::CannotDeleteDefaultProfile);
        }
        let tab_count = self
            .tabs
            .values()
            .filter(|t| t.profile_id == profile_id)
            .count();
        if tab_count > 0 {
            return Err(CoreError::ProfileInUse {
                profile_id,
                tab_count,
            });
        }
        self.profiles.remove(&profile_id);
        self.profile_order.retain(|&id| id != profile_id);
        for ws in self.workspaces.values_mut() {
            if ws.assigned_profile_id == Some(profile_id) {
                ws.assigned_profile_id = None;
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Workspaces & Optional Project Links
    // -------------------------------------------------------------------------

    #[must_use]
    pub fn workspace(&self, id: WorkspaceId) -> Option<&Workspace> {
        self.workspaces.get(&id)
    }

    #[must_use]
    pub fn workspace_by_name(&self, name: &str) -> Option<&Workspace> {
        self.workspaces
            .values()
            .find(|w| w.name.eq_ignore_ascii_case(name.trim()))
    }

    #[must_use]
    pub fn workspaces(&self) -> Vec<&Workspace> {
        self.workspace_order
            .iter()
            .filter_map(|id| self.workspaces.get(id))
            .collect()
    }

    /// Create an optional named workspace (e.g. `Reading`, `shell`, `ginger`).
    ///
    /// `assigned_profile_id = None` inherits `Main`.
    pub fn create_workspace(
        &mut self,
        name: impl Into<String>,
        assigned_profile_id: Option<ProfileId>,
        project_link: Option<ProjectLink>,
        desktop_mapping: Option<DesktopMapping>,
    ) -> Result<WorkspaceId, CoreError> {
        self.create_workspace_with_id(
            name,
            assigned_profile_id,
            project_link,
            desktop_mapping,
            None,
        )
    }

    /// Preserve a stable identity on restore or live view transfer.
    pub fn create_workspace_with_id(
        &mut self,
        name: impl Into<String>,
        assigned_profile_id: Option<ProfileId>,
        project_link: Option<ProjectLink>,
        desktop_mapping: Option<DesktopMapping>,
        saved: Option<WorkspaceId>,
    ) -> Result<WorkspaceId, CoreError> {
        let name = name.into().trim().to_owned();
        if name.is_empty() {
            return Err(CoreError::InvalidName(
                "workspace name cannot be empty".into(),
            ));
        }
        if self.workspace_by_name(&name).is_some() {
            return Err(CoreError::DuplicateWorkspaceName(name));
        }
        if let Some(pid) = assigned_profile_id {
            self.require_human_profile(pid)?;
        }
        let id = saved.unwrap_or_else(|| self.next_workspace_id());
        if self.workspaces.contains_key(&id) {
            return Err(CoreError::DuplicateId(id.to_string()));
        }
        self.workspaces.insert(
            id,
            Workspace {
                id,
                name,
                icon: None,
                assigned_profile_id,
                project_link,
                desktop_mapping,
                cleanup_override: None,
            },
        );
        self.workspace_order.push(id);
        Ok(id)
    }

    /// Reassign a workspace's profile.
    ///
    /// **Invariant:** Affects ONLY newly opened tabs in this workspace.
    /// Existing open tabs strictly preserve their actual `profile_id`.
    pub fn assign_workspace_profile(
        &mut self,
        workspace_id: WorkspaceId,
        profile_id: Option<ProfileId>,
    ) -> Result<(), CoreError> {
        if let Some(pid) = profile_id {
            self.require_human_profile(pid)?;
        }
        let ws = self
            .workspaces
            .get_mut(&workspace_id)
            .ok_or(CoreError::UnknownWorkspace(workspace_id))?;
        ws.assigned_profile_id = profile_id;
        Ok(())
    }

    /// Update independent project links (Git repo, T3 project, dev machine) on a workspace.
    pub fn set_workspace_project_link(
        &mut self,
        workspace_id: WorkspaceId,
        project_link: Option<ProjectLink>,
    ) -> Result<(), CoreError> {
        let ws = self
            .workspaces
            .get_mut(&workspace_id)
            .ok_or(CoreError::UnknownWorkspace(workspace_id))?;
        ws.project_link = project_link;
        Ok(())
    }

    /// Update optional device-local Hyprland display/slot mapping on a workspace.
    pub fn set_workspace_desktop_mapping(
        &mut self,
        workspace_id: WorkspaceId,
        desktop_mapping: Option<DesktopMapping>,
    ) -> Result<(), CoreError> {
        let ws = self
            .workspaces
            .get_mut(&workspace_id)
            .ok_or(CoreError::UnknownWorkspace(workspace_id))?;
        ws.desktop_mapping = desktop_mapping;
        Ok(())
    }

    /// Set or clear the optional semantic icon slug on a workspace (e.g. `"code"`, `"briefcase"`).
    pub fn set_workspace_icon(
        &mut self,
        workspace_id: WorkspaceId,
        icon: Option<String>,
    ) -> Result<(), CoreError> {
        let normalized = icon
            .map(|raw| raw.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        if let Some(ref slug) = normalized
            && (slug.len() > 32
                || !slug
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        {
            return Err(CoreError::InvalidName(format!(
                "invalid workspace icon slug '{slug}'"
            )));
        }
        let ws = self
            .workspaces
            .get_mut(&workspace_id)
            .ok_or(CoreError::UnknownWorkspace(workspace_id))?;
        ws.icon = normalized;
        Ok(())
    }

    /// Set a per-workspace cleanup policy override.
    pub fn set_workspace_cleanup_override(
        &mut self,
        workspace_id: WorkspaceId,
        cleanup_override: Option<CleanupPolicy>,
    ) -> Result<(), CoreError> {
        let ws = self
            .workspaces
            .get_mut(&workspace_id)
            .ok_or(CoreError::UnknownWorkspace(workspace_id))?;
        ws.cleanup_override = cleanup_override;
        Ok(())
    }

    /// Resolve the profile that new tabs in `workspace_id` will inherit.
    pub fn effective_workspace_profile(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<ProfileId, CoreError> {
        let ws = self
            .workspaces
            .get(&workspace_id)
            .ok_or(CoreError::UnknownWorkspace(workspace_id))?;
        Ok(ws.assigned_profile_id.unwrap_or(self.default_profile_id))
    }

    /// If `tab_id`'s actual profile differs from its containing workspace's
    /// currently assigned profile, returns `Some((actual, assigned))`.
    #[must_use]
    pub fn tab_profile_mismatch(&self, tab_id: TabId) -> Option<(ProfileId, ProfileId)> {
        let tab = self.tabs.get(&tab_id)?;
        let win = self.windows.get(&tab.window_id)?;
        let ws_id = win.workspace_id?;
        let ws = self.workspaces.get(&ws_id)?;
        let assigned = ws.assigned_profile_id.unwrap_or(self.default_profile_id);
        if tab.profile_id != assigned {
            Some((tab.profile_id, assigned))
        } else {
            None
        }
    }

    fn require_human_profile(&self, profile_id: ProfileId) -> Result<(), CoreError> {
        let profile = self
            .profiles
            .get(&profile_id)
            .ok_or(CoreError::UnknownProfile(profile_id))?;
        if profile.kind != ProfileKind::Human {
            return Err(CoreError::UnknownProfile(profile_id));
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Windows
    // -------------------------------------------------------------------------

    #[must_use]
    pub fn window(&self, id: WindowId) -> Option<&Window> {
        self.windows.get(&id)
    }

    #[must_use]
    pub fn windows(&self) -> Vec<&Window> {
        self.window_order
            .iter()
            .filter_map(|id| self.windows.get(id))
            .collect()
    }

    #[must_use]
    pub const fn focused_window_id(&self) -> Option<WindowId> {
        self.focused_window_id
    }

    /// Create an ordinary human window (optionally attached to a named workspace).
    pub fn create_window(
        &mut self,
        workspace_id: Option<WorkspaceId>,
    ) -> Result<WindowId, CoreError> {
        self.create_window_with_id(workspace_id, None)
    }

    /// Preserve a stable identity on restore or live view transfer.
    pub fn create_window_with_id(
        &mut self,
        workspace_id: Option<WorkspaceId>,
        saved: Option<WindowId>,
    ) -> Result<WindowId, CoreError> {
        if let Some(ws_id) = workspace_id
            && !self.workspaces.contains_key(&ws_id)
        {
            return Err(CoreError::UnknownWorkspace(ws_id));
        }
        let id = saved.unwrap_or_else(|| self.next_window_id());
        if self.windows.contains_key(&id) {
            return Err(CoreError::DuplicateId(id.to_string()));
        }
        self.windows.insert(
            id,
            Window {
                id,
                kind: WindowKind::Normal,
                workspace_id,
                private_profile_id: None,
                rail_folded: false,
                tabs: Vec::new(),
                mru_tabs: Vec::new(),
                mru_cycle: None,
                slot: None,
            },
        );
        self.window_order.push(id);
        if self.focused_window_id.is_none() {
            self.focused_window_id = Some(id);
        }
        Ok(id)
    }

    /// Create an ephemeral Private window with its own private profile.
    pub fn create_private_window(&mut self) -> Result<WindowId, CoreError> {
        let priv_profile_id = self.next_profile_id();
        self.profiles.insert(
            priv_profile_id,
            Profile {
                id: priv_profile_id,
                name: format!("Private ({priv_profile_id})"),
                kind: ProfileKind::Private,
                storage_key: None,
                is_default: false,
            },
        );
        let id = self.next_window_id();
        self.windows.insert(
            id,
            Window {
                id,
                kind: WindowKind::Private,
                workspace_id: None,
                private_profile_id: Some(priv_profile_id),
                rail_folded: false,
                tabs: Vec::new(),
                mru_tabs: Vec::new(),
                mru_cycle: None,
                slot: None,
            },
        );
        self.window_order.push(id);
        if self.focused_window_id.is_none() {
            self.focused_window_id = Some(id);
        }
        Ok(id)
    }

    /// Move desktop focus to `window_id`, updating `T0` / `T1` across windows.
    pub fn focus_window(
        &mut self,
        window_id: WindowId,
        engine: &mut dyn Engine,
    ) -> Result<(), CoreError> {
        if !self.windows.contains_key(&window_id) {
            return Err(CoreError::UnknownWindow(window_id));
        }
        let prev = self.focused_window_id;
        if prev == Some(window_id) {
            return Ok(());
        }
        self.focused_window_id = Some(window_id);
        if let Some(prev_win_id) = prev
            && let Some(prev_tab) = self.windows.get(&prev_win_id).and_then(Window::focused_tab)
        {
            self.set_tab_visible_unfocused(prev_tab, engine)?;
        }
        if let Some(next_tab) = self.windows.get(&window_id).and_then(Window::focused_tab) {
            self.present_tab_as_focused(next_tab, engine)?;
        }
        Ok(())
    }

    /// Toggle or explicitly set the left vertical rail fold state on `window_id`.
    pub fn set_window_rail_folded(
        &mut self,
        window_id: WindowId,
        folded: bool,
    ) -> Result<(), CoreError> {
        let win = self
            .windows
            .get_mut(&window_id)
            .ok_or(CoreError::UnknownWindow(window_id))?;
        win.rail_folded = folded;
        Ok(())
    }

    /// Close a window and cooperatively close all of its live tabs.
    pub fn close_window(
        &mut self,
        window_id: WindowId,
        engine: &mut dyn Engine,
    ) -> Result<(), CoreError> {
        let tab_ids = self
            .windows
            .get(&window_id)
            .ok_or(CoreError::UnknownWindow(window_id))?
            .tabs
            .clone();
        for tab_id in tab_ids {
            if self.tabs.contains_key(&tab_id) {
                let _ = self.close_tab(tab_id, engine)?;
            }
        }
        let removed = self.windows.remove(&window_id);
        self.window_order.retain(|&id| id != window_id);
        // Clean up window-scoped pins/folders.
        let win_scope = OrgScope::Window(window_id);
        if let Some(fids) = self.top_level_folders.remove(&win_scope) {
            for fid in fids {
                self.remove_folder_tree_unchecked(fid);
            }
        }
        if let Some(pids) = self.top_level_pins.remove(&win_scope) {
            for pid in pids {
                self.pins.remove(&pid);
            }
        }
        if let Some(win) = removed
            && let Some(priv_pid) = win.private_profile_id
        {
            let still_referenced = self
                .windows
                .values()
                .any(|w| w.private_profile_id == Some(priv_pid))
                || self.tabs.values().any(|t| t.profile_id == priv_pid);
            if !still_referenced {
                if let Some(ctx_id) = self.profile_contexts.remove(&priv_pid) {
                    let _ = engine.destroy_context(ctx_id);
                }
                self.profiles.remove(&priv_pid);
            }
        }
        if self.focused_window_id == Some(window_id) {
            self.focused_window_id = self.window_order.first().copied();
            if let Some(new_focus_win) = self.focused_window_id
                && let Some(tab_id) = self
                    .windows
                    .get(&new_focus_win)
                    .and_then(Window::focused_tab)
            {
                self.present_tab_as_focused(tab_id, engine)?;
            }
        }
        Ok(())
    }

    /// Return predictable top-level vertical rail entries for `Ctrl+1..9`
    /// numbering (`docs/organization.md` §2 & `docs/windows.md` §3).
    ///
    /// Collapsed folders occupy 1 entry (children never shift shortcut numbers),
    /// and a 2-pane split pair occupies 1 paired entry.
    pub fn visible_rail_entries(&self, window_id: WindowId) -> Result<Vec<RailEntry>, CoreError> {
        let win = self
            .windows
            .get(&window_id)
            .ok_or(CoreError::UnknownWindow(window_id))?;
        let scope = self.org_scope_for_window(window_id)?;
        let mut entries = Vec::new();

        if let Some(pin_ids) = self.top_level_pins.get(&scope) {
            for &pin_id in pin_ids {
                entries.push(RailEntry::Pin(pin_id));
            }
        }
        // Pinned / Stashed top-level folders live in the top pinned section.
        if let Some(folder_ids) = self.top_level_folders.get(&scope) {
            for &folder_id in folder_ids {
                if let Some(folder) = self.folders.get(&folder_id)
                    && folder.kind != FolderKind::Dynamic
                {
                    entries.push(RailEntry::Folder {
                        folder_id,
                        collapsed: folder.collapsed,
                        contains_active: self.folder_contains_active_tab(window_id, folder_id),
                        item_count: self.folder_total_pin_count(folder_id),
                    });
                }
            }
        }
        // Unpinned tab-group folders (`FolderKind::Dynamic`) live in the open tabs section.
        if let Some(folder_ids) = self.top_level_folders.get(&scope) {
            for &folder_id in folder_ids {
                if let Some(folder) = self.folders.get(&folder_id)
                    && folder.kind == FolderKind::Dynamic
                {
                    entries.push(RailEntry::Folder {
                        folder_id,
                        collapsed: folder.collapsed,
                        contains_active: self.folder_contains_active_tab(window_id, folder_id),
                        item_count: self.folder_total_pin_count(folder_id),
                    });
                }
            }
        }

        let mut seen_pairs = BTreeSet::new();
        for &tab_id in &win.tabs {
            let Some(tab) = self.tabs.get(&tab_id) else {
                continue;
            };
            if tab.is_pinned() || tab.folder_id.is_some() {
                continue;
            }
            if let Some(pair_id) = tab.split_pair_id {
                if seen_pairs.insert(pair_id) {
                    entries.push(RailEntry::SplitPair(pair_id));
                }
            } else {
                entries.push(RailEntry::Tab(tab_id));
            }
        }
        Ok(entries)
    }

    fn org_scope_for_window(&self, window_id: WindowId) -> Result<OrgScope, CoreError> {
        let win = self
            .windows
            .get(&window_id)
            .ok_or(CoreError::UnknownWindow(window_id))?;
        Ok(match win.workspace_id {
            Some(ws_id) => OrgScope::Workspace(ws_id),
            None => OrgScope::Window(window_id),
        })
    }

    // -------------------------------------------------------------------------
    // Tabs, Ordering, Navigation, MRU & Opener Focus Return
    // -------------------------------------------------------------------------

    #[must_use]
    pub fn tab(&self, id: TabId) -> Option<&Tab> {
        self.tabs.get(&id)
    }

    #[must_use]
    pub fn tabs(&self) -> Vec<&Tab> {
        self.tabs.values().collect()
    }

    #[must_use]
    pub fn tab_by_view(&self, view_id: ViewId) -> Option<&Tab> {
        let tab_id = self.view_to_tab.get(&view_id)?;
        self.tabs.get(tab_id)
    }

    /// Open a tab inside `window_id`.
    ///
    /// Resolves the tab's actual profile once at creation time (workspace
    /// assigned profile -> `Main`, or private window's ephemeral profile).
    pub fn open_tab(
        &mut self,
        window_id: WindowId,
        url: impl Into<String>,
        options: OpenTabOptions,
        engine: &mut dyn Engine,
    ) -> Result<TabId, CoreError> {
        self.open_tab_with_id(window_id, url, options, engine, None)
    }

    /// Preserve a stable identity on restore or live view transfer.
    pub fn open_tab_with_id(
        &mut self,
        window_id: WindowId,
        url: impl Into<String>,
        options: OpenTabOptions,
        engine: &mut dyn Engine,
        saved: Option<TabId>,
    ) -> Result<TabId, CoreError> {
        let url = url.into();
        let (is_private, profile_id, window_has_slot) = {
            let win = self
                .windows
                .get(&window_id)
                .ok_or(CoreError::UnknownWindow(window_id))?;
            if let Some(opener_id) = options.opener_tab_id
                && !self.tabs.contains_key(&opener_id)
            {
                return Err(CoreError::UnknownTab(opener_id));
            }
            let pid = if win.is_private() {
                let priv_pid = win
                    .private_profile_id
                    .ok_or(CoreError::UnknownWindow(window_id))?;
                if let Some(override_pid) = options.profile_override
                    && override_pid != priv_pid
                {
                    return Err(CoreError::UnknownProfile(override_pid));
                }
                priv_pid
            } else if let Some(override_pid) = options.profile_override {
                self.require_human_profile(override_pid)?;
                override_pid
            } else if let Some(ws_id) = win.workspace_id {
                self.effective_workspace_profile(ws_id)?
            } else {
                self.default_profile_id
            };
            (win.is_private(), pid, win.slot.is_some())
        };

        let should_activate = options.activate || (!options.cold && !window_has_slot);
        let now = self.now_monotonic();
        let tab_id = saved.unwrap_or_else(|| self.next_tab_id());
        if self.tabs.contains_key(&tab_id) {
            return Err(CoreError::DuplicateId(tab_id.to_string()));
        }

        if options.cold && !should_activate {
            let tab = Tab {
                id: tab_id,
                window_id,
                profile_id,
                opener_tab_id: options.opener_tab_id,
                pin_id: None,
                global_pin_id: None,
                split_pair_id: None,
                folder_id: None,
                view_id: None,
                current_document_id: None,
                current_url: url.clone(),
                title: options.title.unwrap_or(url),
                is_loading: false,
                has_post_data: false,
                can_go_back: false,
                can_go_forward: false,
                crashed: false,
                is_private,
                lifecycle: TabLifecycleState::new(TabLifecycleTier::T5Cold, now),
            };
            self.tabs.insert(tab_id, tab);
            if let Some(win) = self.windows.get_mut(&window_id) {
                win.tabs.push(tab_id);
                win.mru_tabs.push(tab_id);
            }
            return Ok(tab_id);
        }

        let context_id = self.ensure_context_for_profile(profile_id, engine)?;
        let initially_hidden = !should_activate;
        let view_id = engine.create_view(CreateViewSpec {
            context_id,
            initial_url: Some(url.clone()),
            geometry: ViewportGeometry::default(),
            initially_hidden,
        })?;

        let initial_tier = if should_activate {
            if self.focused_window_id == Some(window_id) {
                TabLifecycleTier::T0Focused
            } else {
                TabLifecycleTier::T1VisibleUnfocused
            }
        } else {
            TabLifecycleTier::T2Hidden
        };

        let tab = Tab {
            id: tab_id,
            window_id,
            profile_id,
            opener_tab_id: options.opener_tab_id,
            pin_id: None,
            global_pin_id: None,
            split_pair_id: None,
            folder_id: None,
            view_id: Some(view_id),
            current_document_id: None,
            current_url: url.clone(),
            title: options.title.unwrap_or(url),
            is_loading: false,
            has_post_data: false,
            can_go_back: false,
            can_go_forward: false,
            crashed: false,
            is_private,
            lifecycle: TabLifecycleState::new(initial_tier, now),
        };
        self.tabs.insert(tab_id, tab);
        self.view_to_tab.insert(view_id, tab_id);

        if let Some(win) = self.windows.get_mut(&window_id) {
            win.tabs.push(tab_id);
            if !should_activate {
                win.mru_tabs.push(tab_id);
            }
        }

        if should_activate {
            self.activate_tab_in_window(window_id, tab_id, engine)?;
        }
        Ok(tab_id)
    }

    /// Restore an ordinary tab as `T5: Cold` metadata without creating any engine view.
    pub fn restore_cold_tab(
        &mut self,
        window_id: WindowId,
        url: impl Into<String>,
        title: impl Into<String>,
        profile_id: Option<ProfileId>,
    ) -> Result<TabId, CoreError> {
        self.restore_cold_tab_with_id(window_id, url, title, profile_id, None)
    }

    /// Preserve a stable identity on restore or live view transfer.
    pub fn restore_cold_tab_with_id(
        &mut self,
        window_id: WindowId,
        url: impl Into<String>,
        title: impl Into<String>,
        profile_id: Option<ProfileId>,
        saved: Option<TabId>,
    ) -> Result<TabId, CoreError> {
        let win = self
            .windows
            .get(&window_id)
            .ok_or(CoreError::UnknownWindow(window_id))?;
        if win.is_private() {
            return Err(CoreError::PrivacyBoundaryViolation {
                tab_id: TabId::from_ulid(omasium_engine::Ulid::NIL),
                target_window_id: window_id,
            });
        }
        let resolved_profile = match profile_id {
            Some(pid) => {
                self.require_human_profile(pid)?;
                pid
            }
            None => match win.workspace_id {
                Some(ws_id) => self.effective_workspace_profile(ws_id)?,
                None => self.default_profile_id,
            },
        };
        let tab_id = saved.unwrap_or_else(|| self.next_tab_id());
        if self.tabs.contains_key(&tab_id) {
            return Err(CoreError::DuplicateId(tab_id.to_string()));
        }
        let now = self.now_monotonic();
        self.tabs.insert(
            tab_id,
            Tab {
                id: tab_id,
                window_id,
                profile_id: resolved_profile,
                opener_tab_id: None,
                pin_id: None,
                global_pin_id: None,
                split_pair_id: None,
                folder_id: None,
                view_id: None,
                current_document_id: None,
                current_url: url.into(),
                title: title.into(),
                is_loading: false,
                has_post_data: false,
                can_go_back: false,
                can_go_forward: false,
                crashed: false,
                is_private: false,
                lifecycle: TabLifecycleState::new(TabLifecycleTier::T5Cold, now),
            },
        );
        if let Some(win) = self.windows.get_mut(&window_id) {
            win.tabs.push(tab_id);
            win.mru_tabs.push(tab_id);
        }
        Ok(tab_id)
    }

    /// Activate `tab_id` inside its owning window (and focus that window).
    ///
    /// - If `tab_id` belongs to a [`SplitPair`], atomically restores BOTH panes
    ///   (`focused` pane -> `T0`, sibling -> `T1`).
    /// - If `tab_id` (or its split sibling) is `T3: Frozen`, thaws it while
    ///   hidden first (`Page.setWebLifecycleState("active")`) before `Show`.
    /// - If `tab_id` (or its split sibling) is `T4: Hibernated` or `T5: Cold`,
    ///   materializes a live view in its actual `profile_id`.
    pub fn activate_tab(
        &mut self,
        tab_id: TabId,
        engine: &mut dyn Engine,
    ) -> Result<(), CoreError> {
        let window_id = self
            .tabs
            .get(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?
            .window_id;
        if self.focused_window_id != Some(window_id) {
            if let Some(prev_win) = self.focused_window_id
                && let Some(prev_tab) = self.windows.get(&prev_win).and_then(Window::focused_tab)
            {
                self.set_tab_visible_unfocused(prev_tab, engine)?;
            }
            self.focused_window_id = Some(window_id);
        }
        self.activate_tab_in_window(window_id, tab_id, engine)
    }

    fn activate_tab_in_window(
        &mut self,
        window_id: WindowId,
        tab_id: TabId,
        engine: &mut dyn Engine,
    ) -> Result<(), CoreError> {
        let new_slot = if let Some(pair_id) = self.tabs.get(&tab_id).and_then(|t| t.split_pair_id) {
            let pair = self
                .split_pairs
                .get_mut(&pair_id)
                .ok_or(CoreError::UnknownSplitPair(pair_id))?;
            let pane = pair.pane_of(tab_id).unwrap_or(SplitPane::Primary);
            pair.last_focused = pane;
            pair.to_content_slot(pane)
        } else {
            ContentSlot::Single(tab_id)
        };

        let old_visible: Vec<TabId> = self
            .windows
            .get(&window_id)
            .and_then(|w| w.slot.as_ref())
            .map(ContentSlot::visible_tabs)
            .unwrap_or_default();
        let new_visible = new_slot.visible_tabs();

        // Hide any previously displayed tab(s) that are no longer visible in `new_slot`.
        for old_tab in old_visible {
            if !new_visible.contains(&old_tab) && self.tabs.contains_key(&old_tab) {
                self.hide_tab(old_tab, engine)?;
            }
        }

        if let Some(win) = self.windows.get_mut(&window_id) {
            win.slot = Some(new_slot);
            win.record_mru(tab_id);
        }

        let is_focused_win = self.focused_window_id == Some(window_id);
        if is_focused_win {
            self.present_tab_as_focused(new_slot.focused_tab(), engine)?;
        } else {
            self.present_tab_as_visible_unfocused(new_slot.focused_tab(), engine)?;
        }
        if let Some(sibling) = new_slot.unfocused_tab() {
            self.present_tab_as_visible_unfocused(sibling, engine)?;
        }
        Ok(())
    }

    /// Navigate `tab_id` to `url` (waking a cold/hibernated tab if needed).
    pub fn navigate_tab(
        &mut self,
        tab_id: TabId,
        url: impl Into<String>,
        engine: &mut dyn Engine,
    ) -> Result<(), CoreError> {
        let url = url.into();
        if !self.tabs.contains_key(&tab_id) {
            return Err(CoreError::UnknownTab(tab_id));
        }
        let view_id = match self.tabs.get(&tab_id).and_then(|t| t.view_id) {
            Some(vid) => vid,
            None => self.wake_tab(tab_id, engine)?,
        };
        let rev = engine.bump_activity_revision(view_id)?;
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.activity_revision = rev;
            tab.lifecycle.pending = None;
        }
        engine.navigate(view_id, &url)?;
        Ok(())
    }

    /// Reload `tab_id` (commits a fresh [`DocumentId`] even on the same URL).
    pub fn reload_tab(&mut self, tab_id: TabId, engine: &mut dyn Engine) -> Result<(), CoreError> {
        let view_id = self
            .tabs
            .get(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?
            .view_id
            .ok_or(CoreError::TabNotLive(tab_id))?;
        let rev = engine.bump_activity_revision(view_id)?;
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.activity_revision = rev;
        }
        engine.reload(view_id)?;
        Ok(())
    }

    pub fn go_back(&mut self, tab_id: TabId, engine: &mut dyn Engine) -> Result<(), CoreError> {
        let view_id = self
            .tabs
            .get(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?
            .view_id
            .ok_or(CoreError::TabNotLive(tab_id))?;
        let rev = engine.bump_activity_revision(view_id)?;
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.activity_revision = rev;
        }
        engine.go_back(view_id)?;
        Ok(())
    }

    pub fn go_forward(&mut self, tab_id: TabId, engine: &mut dyn Engine) -> Result<(), CoreError> {
        let view_id = self
            .tabs
            .get(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?
            .view_id
            .ok_or(CoreError::TabNotLive(tab_id))?;
        let rev = engine.bump_activity_revision(view_id)?;
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.activity_revision = rev;
        }
        engine.go_forward(view_id)?;
        Ok(())
    }

    /// Move `tab_id` to `new_index` inside `window_id`'s ordered tab list.
    /// Stable [`TabId`] does not change when visible indices shift.
    pub fn reorder_tab(
        &mut self,
        window_id: WindowId,
        tab_id: TabId,
        new_index: usize,
    ) -> Result<(), CoreError> {
        let win = self
            .windows
            .get_mut(&window_id)
            .ok_or(CoreError::UnknownWindow(window_id))?;
        let Some(old_index) = win.tab_index(tab_id) else {
            return Err(CoreError::TabNotInWindow { tab_id, window_id });
        };
        let clamped = new_index.min(win.tabs.len().saturating_sub(1));
        if old_index == clamped {
            return Ok(());
        }
        let id = win.tabs.remove(old_index);
        win.tabs.insert(clamped, id);
        Ok(())
    }

    /// Close `tab_id` and return the newly focused tab in its window (if any).
    ///
    /// Focus return rules:
    /// 1. If `tab_id` is one pane of a 2-pane split, collapses the split cleanly
    ///    to `ContentSlot::Single(sibling)` and focuses `sibling`.
    /// 2. Otherwise, if `tab.opener_tab_id` is still open in the same window,
    ///    returns focus to the parent opener tab (`docs/organization.md` §5).
    /// 3. Otherwise, falls back to the most recently focused remaining tab in
    ///    `window.mru_tabs` (or the nearest tab in `window.tabs`).
    pub fn close_tab(
        &mut self,
        tab_id: TabId,
        engine: &mut dyn Engine,
    ) -> Result<Option<TabId>, CoreError> {
        let tab = self
            .tabs
            .remove(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?;
        let window_id = tab.window_id;

        if let Some(view_id) = tab.view_id {
            self.view_to_tab.remove(&view_id);
            let _ = engine.apply_lifecycle_op(
                view_id,
                TabLifecycleOp::Close {
                    mode: CloseMode::Forced,
                    expected_revision: tab.lifecycle.activity_revision,
                },
            );
        }

        // Detach from any tab-group folder cleanly.
        if let Some(fid) = tab.folder_id
            && let Some(folder) = self.folders.get_mut(&fid)
        {
            folder.tabs.retain(|&tid| tid != tab_id);
        }

        // Unlink pin/global_pin -> tab returns pin to cold metadata cleanly.
        if let Some(pin_id) = tab.pin_id
            && let Some(pin) = self.pins.get_mut(&pin_id)
        {
            pin.tab_id = None;
        }
        if let Some(gpin_id) = tab.global_pin_id
            && let Some(gpin) = self.global_pins.iter_mut().find(|g| g.id == gpin_id)
        {
            gpin.tab_id = None;
        }

        // Dissolve split pair if this tab belonged to one.
        let mut surviving_split_sibling = None;
        if let Some(pair_id) = tab.split_pair_id
            && let Some(pair) = self.split_pairs.remove(&pair_id)
            && let Some(sibling) = pair.sibling_of(tab_id)
        {
            surviving_split_sibling = Some(sibling);
            if let Some(sib_tab) = self.tabs.get_mut(&sibling) {
                sib_tab.split_pair_id = None;
            }
        }

        let was_visible = self
            .windows
            .get(&window_id)
            .and_then(|w| w.slot.as_ref())
            .is_some_and(|s| s.contains(tab_id));

        if let Some(win) = self.windows.get_mut(&window_id) {
            win.remove_tab_membership(tab_id);
            if was_visible {
                win.slot = None;
            }
        }

        if !was_visible {
            return Ok(self.windows.get(&window_id).and_then(Window::focused_tab));
        }

        // Determine next focused tab cleanly.
        let next_focus = if let Some(sibling) = surviving_split_sibling
            && self.tabs.contains_key(&sibling)
        {
            Some(sibling)
        } else if let Some(opener) = tab.opener_tab_id
            && self
                .windows
                .get(&window_id)
                .is_some_and(|w| w.tabs.contains(&opener))
        {
            Some(opener)
        } else {
            self.windows.get(&window_id).and_then(|w| {
                w.mru_tabs
                    .first()
                    .copied()
                    .or_else(|| w.tabs.first().copied())
            })
        };

        if let Some(next_id) = next_focus {
            self.activate_tab_in_window(window_id, next_id, engine)?;
        }
        Ok(next_focus)
    }

    /// Close all non-protected tabs opened from `parent_tab_id` (`tab.close_children`).
    pub fn close_child_tabs(
        &mut self,
        parent_tab_id: TabId,
        engine: &mut dyn Engine,
    ) -> Result<Vec<TabId>, CoreError> {
        if !self.tabs.contains_key(&parent_tab_id) {
            return Err(CoreError::UnknownTab(parent_tab_id));
        }
        let now = self.now_monotonic();
        let children: Vec<TabId> = self
            .tabs
            .values()
            .filter(|t| t.opener_tab_id == Some(parent_tab_id))
            .filter(|t| {
                !t.is_pinned()
                    && t.freeze_blockers(now, &self.config.memory)
                        .into_iter()
                        .all(|r| r == ProtectionReason::Visible)
            })
            .map(|t| t.id)
            .collect();
        let mut closed = Vec::new();
        for child_id in children {
            if self.tabs.contains_key(&child_id) {
                let _ = self.close_tab(child_id, engine)?;
                closed.push(child_id);
            }
        }
        Ok(closed)
    }

    // -------------------------------------------------------------------------
    // Frozen `Ctrl+Tab` MRU Switcher
    // -------------------------------------------------------------------------

    /// Begin a frozen `Ctrl+Tab` MRU cycle without mutating `mru_tabs` until commit.
    pub fn begin_mru_cycle(&mut self, window_id: WindowId) -> Result<Option<TabId>, CoreError> {
        let win = self
            .windows
            .get_mut(&window_id)
            .ok_or(CoreError::UnknownWindow(window_id))?;
        if win.mru_tabs.is_empty() {
            return Ok(None);
        }
        let original = win.focused_tab();
        let cursor = usize::from(win.mru_tabs.len() > 1);
        let selected = win.mru_tabs[cursor];
        win.mru_cycle = Some(MruCycleState {
            frozen_order: win.mru_tabs.clone(),
            cursor,
            original_tab: original,
        });
        Ok(Some(selected))
    }

    /// Step forward or backward inside the frozen `Ctrl+Tab` MRU order.
    pub fn step_mru_cycle(
        &mut self,
        window_id: WindowId,
        forward: bool,
    ) -> Result<Option<TabId>, CoreError> {
        let win = self
            .windows
            .get_mut(&window_id)
            .ok_or(CoreError::UnknownWindow(window_id))?;
        let Some(cycle) = &mut win.mru_cycle else {
            return Ok(None);
        };
        let len = cycle.frozen_order.len();
        if len == 0 {
            return Ok(None);
        }
        cycle.cursor = if forward {
            (cycle.cursor + 1) % len
        } else {
            (cycle.cursor + len - 1) % len
        };
        Ok(Some(cycle.frozen_order[cycle.cursor]))
    }

    /// Commit the active `Ctrl+Tab` cycle, activating the selected tab and
    /// updating `mru_tabs`.
    pub fn commit_mru_cycle(
        &mut self,
        window_id: WindowId,
        engine: &mut dyn Engine,
    ) -> Result<Option<TabId>, CoreError> {
        let selected = {
            let win = self
                .windows
                .get_mut(&window_id)
                .ok_or(CoreError::UnknownWindow(window_id))?;
            win.mru_cycle
                .take()
                .and_then(|c| c.frozen_order.get(c.cursor).copied())
        };
        if let Some(tab_id) = selected
            && self.tabs.contains_key(&tab_id)
        {
            self.activate_tab(tab_id, engine)?;
        }
        Ok(selected)
    }

    /// Cancel an active `Ctrl+Tab` cycle without changing focus or MRU order.
    pub fn cancel_mru_cycle(&mut self, window_id: WindowId) -> Result<(), CoreError> {
        let win = self
            .windows
            .get_mut(&window_id)
            .ok_or(CoreError::UnknownWindow(window_id))?;
        win.mru_cycle = None;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Pins, Pinned Folders (depth <= 2), Global Pins & Cold Metadata Restore
    // -------------------------------------------------------------------------

    #[must_use]
    pub fn pin(&self, id: PinId) -> Option<&Pin> {
        self.pins.get(&id)
    }

    #[must_use]
    pub fn folder(&self, id: FolderId) -> Option<&Folder> {
        self.folders.get(&id)
    }

    #[must_use]
    pub fn global_pins(&self) -> &[GlobalPin] {
        &self.global_pins
    }

    #[must_use]
    pub fn folder_depth(&self, folder_id: FolderId) -> Option<u8> {
        let folder = self.folders.get(&folder_id)?;
        let mut depth = 1u8;
        let mut parent = folder.parent_folder_id;
        while let Some(pid) = parent {
            depth = depth.saturating_add(1);
            parent = self.folders.get(&pid).and_then(|f| f.parent_folder_id);
        }
        Some(depth)
    }

    fn folder_subtree_height(&self, folder_id: FolderId) -> u8 {
        let Some(folder) = self.folders.get(&folder_id) else {
            return 0;
        };
        let child_max = folder
            .child_folders
            .iter()
            .map(|&cid| self.folder_subtree_height(cid))
            .max()
            .unwrap_or(0);
        1u8.saturating_add(child_max)
    }

    fn folder_total_pin_count(&self, folder_id: FolderId) -> usize {
        let Some(folder) = self.folders.get(&folder_id) else {
            return 0;
        };
        let sub: usize = folder
            .child_folders
            .iter()
            .map(|&cid| self.folder_total_pin_count(cid))
            .sum();
        folder.pins.len() + folder.tabs.len() + sub
    }

    /// List all top-level folders belonging to `scope` in rail order.
    #[must_use]
    pub fn top_level_folders(&self, scope: OrgScope) -> Vec<&Folder> {
        self.top_level_folders
            .get(&scope)
            .map(|ids| ids.iter().filter_map(|id| self.folders.get(id)).collect())
            .unwrap_or_default()
    }

    /// List all pins belonging to `scope` in deterministic rail order
    /// (top-level pins first, then pins inside top-level folders and depth-2 subfolders).
    #[must_use]
    pub fn pins_in_scope(&self, scope: OrgScope) -> Vec<&Pin> {
        let mut out = Vec::new();
        if let Some(ids) = self.top_level_pins.get(&scope) {
            for id in ids {
                if let Some(pin) = self.pins.get(id) {
                    out.push(pin);
                }
            }
        }
        for folder in self.top_level_folders(scope) {
            for pid in &folder.pins {
                if let Some(pin) = self.pins.get(pid) {
                    out.push(pin);
                }
            }
            for &child_id in &folder.child_folders {
                if let Some(child) = self.folders.get(&child_id) {
                    for pid in &child.pins {
                        if let Some(pin) = self.pins.get(pid) {
                            out.push(pin);
                        }
                    }
                }
            }
        }
        out
    }

    /// Whether the active focused tab of `window_id` lives inside `folder_id`
    /// (including depth-2 subfolders), so a collapsed folder shows active focus.
    #[must_use]
    pub fn folder_contains_active_tab(&self, window_id: WindowId, folder_id: FolderId) -> bool {
        let Some(active_tab) = self.windows.get(&window_id).and_then(Window::focused_tab) else {
            return false;
        };
        let Some(folder) = self.folders.get(&folder_id) else {
            return false;
        };
        if folder.tabs.contains(&active_tab) {
            return true;
        }
        if folder
            .pins
            .iter()
            .filter_map(|pid| self.pins.get(pid))
            .any(|pin| pin.tab_id == Some(active_tab))
        {
            return true;
        }
        folder
            .child_folders
            .iter()
            .any(|&child_id| self.folder_contains_active_tab(window_id, child_id))
    }

    /// Create a Pinned Folder enforcing hard depth cap `<= 2`.
    pub fn create_folder(
        &mut self,
        scope: OrgScope,
        parent_folder_id: Option<FolderId>,
        title: impl Into<String>,
        kind: FolderKind,
        collapsed: bool,
    ) -> Result<FolderId, CoreError> {
        self.validate_org_scope(scope)?;
        let title = title.into().trim().to_owned();
        if title.is_empty() {
            return Err(CoreError::InvalidName(
                "folder title cannot be empty".into(),
            ));
        }
        if let Some(parent_id) = parent_folder_id {
            let parent = self
                .folders
                .get(&parent_id)
                .ok_or(CoreError::UnknownFolder(parent_id))?;
            if parent.scope != scope {
                return Err(CoreError::ScopeMismatch {
                    expected: scope.to_string(),
                    actual: parent.scope.to_string(),
                });
            }
            let parent_depth = self.folder_depth(parent_id).unwrap_or(MAX_FOLDER_DEPTH);
            if parent_depth >= MAX_FOLDER_DEPTH {
                return Err(CoreError::FolderDepthExceeded {
                    max_depth: MAX_FOLDER_DEPTH,
                });
            }
        }
        let id = self.next_folder_id();
        self.folders.insert(
            id,
            Folder {
                id,
                scope,
                parent_folder_id,
                title,
                kind,
                collapsed,
                child_folders: Vec::new(),
                pins: Vec::new(),
                tabs: Vec::new(),
            },
        );
        if let Some(parent_id) = parent_folder_id {
            if let Some(parent) = self.folders.get_mut(&parent_id) {
                parent.child_folders.push(id);
            }
        } else {
            self.top_level_folders.entry(scope).or_default().push(id);
        }
        Ok(id)
    }

    pub fn rename_folder(
        &mut self,
        folder_id: FolderId,
        new_title: impl Into<String>,
    ) -> Result<(), CoreError> {
        let new_title = new_title.into().trim().to_owned();
        if new_title.is_empty() {
            return Err(CoreError::InvalidName(
                "folder title cannot be empty".into(),
            ));
        }
        let folder = self
            .folders
            .get_mut(&folder_id)
            .ok_or(CoreError::UnknownFolder(folder_id))?;
        folder.title = new_title;
        Ok(())
    }

    /// Move `folder_id` under `new_parent` (`None` = top level), enforcing no
    /// cycles and hard depth cap `target_depth + subtree_height <= 2`.
    pub fn move_folder(
        &mut self,
        folder_id: FolderId,
        new_parent: Option<FolderId>,
    ) -> Result<(), CoreError> {
        let (scope, old_parent) = {
            let f = self
                .folders
                .get(&folder_id)
                .ok_or(CoreError::UnknownFolder(folder_id))?;
            (f.scope, f.parent_folder_id)
        };
        if old_parent == new_parent {
            return Ok(());
        }
        if let Some(target_id) = new_parent {
            if target_id == folder_id || self.is_folder_descendant(target_id, folder_id) {
                return Err(CoreError::FolderCycle {
                    folder_id,
                    target_parent_id: target_id,
                });
            }
            let target = self
                .folders
                .get(&target_id)
                .ok_or(CoreError::UnknownFolder(target_id))?;
            if target.scope != scope {
                return Err(CoreError::ScopeMismatch {
                    expected: scope.to_string(),
                    actual: target.scope.to_string(),
                });
            }
            let target_depth = self.folder_depth(target_id).unwrap_or(MAX_FOLDER_DEPTH);
            let subtree_height = self.folder_subtree_height(folder_id);
            if target_depth.saturating_add(subtree_height) > MAX_FOLDER_DEPTH {
                return Err(CoreError::FolderDepthExceeded {
                    max_depth: MAX_FOLDER_DEPTH,
                });
            }
        }
        // Detach from old parent/top-level.
        if let Some(old_pid) = old_parent {
            if let Some(p) = self.folders.get_mut(&old_pid) {
                p.child_folders.retain(|&id| id != folder_id);
            }
        } else if let Some(list) = self.top_level_folders.get_mut(&scope) {
            list.retain(|&id| id != folder_id);
        }
        // Attach to new parent/top-level.
        if let Some(new_pid) = new_parent {
            if let Some(p) = self.folders.get_mut(&new_pid) {
                p.child_folders.push(folder_id);
            }
        } else {
            self.top_level_folders
                .entry(scope)
                .or_default()
                .push(folder_id);
        }
        if let Some(f) = self.folders.get_mut(&folder_id) {
            f.parent_folder_id = new_parent;
        }
        Ok(())
    }

    /// Effective folder containing `tab_id`: either its open tab-group folder
    /// (`tab.folder_id`) or the pinned folder owning its linked pin (`pin.folder_id`).
    #[must_use]
    pub fn effective_tab_folder(&self, tab_id: TabId) -> Option<FolderId> {
        let tab = self.tabs.get(&tab_id)?;
        tab.folder_id
            .or_else(|| tab.pin_id.and_then(|pid| self.pins.get(&pid)?.folder_id))
    }

    /// Reorder `folder_id` within its parent folder (depth 2) or top-level scope (depth 1).
    pub fn reorder_folder(
        &mut self,
        folder_id: FolderId,
        new_index: usize,
    ) -> Result<usize, CoreError> {
        let (scope, parent) = {
            let folder = self
                .folders
                .get(&folder_id)
                .ok_or(CoreError::UnknownFolder(folder_id))?;
            (folder.scope, folder.parent_folder_id)
        };
        let list = if let Some(pid) = parent {
            &mut self
                .folders
                .get_mut(&pid)
                .ok_or(CoreError::UnknownFolder(pid))?
                .child_folders
        } else {
            self.top_level_folders
                .get_mut(&scope)
                .ok_or(CoreError::UnknownFolder(folder_id))?
        };
        let Some(pos) = list.iter().position(|&id| id == folder_id) else {
            return Err(CoreError::UnknownFolder(folder_id));
        };
        let id = list.remove(pos);
        let clamped = new_index.min(list.len());
        list.insert(clamped, id);
        Ok(clamped)
    }

    pub fn toggle_folder(&mut self, folder_id: FolderId) -> Result<bool, CoreError> {
        let folder = self
            .folders
            .get_mut(&folder_id)
            .ok_or(CoreError::UnknownFolder(folder_id))?;
        folder.collapsed = !folder.collapsed;
        Ok(folder.collapsed)
    }

    pub fn set_folder_collapsed(
        &mut self,
        folder_id: FolderId,
        collapsed: bool,
    ) -> Result<(), CoreError> {
        let folder = self
            .folders
            .get_mut(&folder_id)
            .ok_or(CoreError::UnknownFolder(folder_id))?;
        folder.collapsed = collapsed;
        Ok(())
    }

    /// Move an open tab into a folder (or out to ungrouped tabs when `target_folder` is `None`).
    ///
    /// - Moving into a [`FolderKind::Pinned`] folder pins the tab inside that folder.
    /// - Moving into a [`FolderKind::Dynamic`] (or [`FolderKind::Stashed`]) folder groups it as
    ///   an open tab inside the folder (unpinning first if it was previously pinned).
    /// - Moving out (`None`) detaches from any tab group folder (or moves a pinned tab's pin to
    ///   top-level pins).
    pub fn move_tab_to_folder(
        &mut self,
        tab_id: TabId,
        target_folder: Option<FolderId>,
    ) -> Result<(), CoreError> {
        let (window_id, is_private, old_folder, existing_pin) = {
            let tab = self
                .tabs
                .get(&tab_id)
                .ok_or(CoreError::UnknownTab(tab_id))?;
            (tab.window_id, tab.is_private, tab.folder_id, tab.pin_id)
        };
        if is_private {
            return Err(CoreError::PrivacyBoundaryViolation {
                tab_id,
                target_window_id: window_id,
            });
        }
        let scope = self.org_scope_for_window(window_id)?;

        let Some(fid) = target_folder else {
            if let Some(prev_fid) = old_folder {
                if let Some(f) = self.folders.get_mut(&prev_fid) {
                    f.tabs.retain(|&id| id != tab_id);
                }
                if let Some(tab) = self.tabs.get_mut(&tab_id) {
                    tab.folder_id = None;
                }
            }
            if let Some(pid) = existing_pin {
                self.move_pin(pid, None)?;
            }
            return Ok(());
        };

        let (folder_scope, folder_kind) = {
            let folder = self
                .folders
                .get(&fid)
                .ok_or(CoreError::UnknownFolder(fid))?;
            (folder.scope, folder.kind)
        };
        if folder_scope != scope {
            return Err(CoreError::ScopeMismatch {
                expected: scope.to_string(),
                actual: folder_scope.to_string(),
            });
        }

        // Detach from any previous tab-group folder first.
        if let Some(prev_fid) = old_folder
            && prev_fid != fid
            && let Some(prev) = self.folders.get_mut(&prev_fid)
        {
            prev.tabs.retain(|&id| id != tab_id);
        }

        if folder_kind == FolderKind::Pinned {
            if let Some(tab) = self.tabs.get_mut(&tab_id) {
                tab.folder_id = None;
            }
            self.pin_tab(tab_id, Some(fid))?;
        } else {
            if let Some(pid) = existing_pin {
                let _ = self.unpin(pid)?;
            }
            if let Some(tab) = self.tabs.get_mut(&tab_id) {
                tab.folder_id = Some(fid);
            }
            if let Some(folder) = self.folders.get_mut(&fid)
                && !folder.tabs.contains(&tab_id)
            {
                folder.tabs.push(tab_id);
            }
        }
        Ok(())
    }

    /// Pin (`pinned = true`) or unpin (`pinned = false`) a folder and its depth-2 child folders.
    ///
    /// - Pinning promotes a tab-group folder to [`FolderKind::Pinned`] and pins all grouped live
    ///   tabs inside it without reloading their views.
    /// - Unpinning converts a [`FolderKind::Pinned`] folder to [`FolderKind::Dynamic`] and turns
    ///   its pins back into grouped open tabs (materializing any cold pins as cold tabs so zero
    ///   items are lost).
    pub fn set_folder_pinned(
        &mut self,
        folder_id: FolderId,
        pinned: bool,
    ) -> Result<(), CoreError> {
        let (scope, root_id) = {
            let folder = self
                .folders
                .get(&folder_id)
                .ok_or(CoreError::UnknownFolder(folder_id))?;
            // Pinning/unpinning operates on the whole top-level folder tree so parent & child
            // folders stay in the same pinned/unpinned rail section.
            (folder.scope, folder.parent_folder_id.unwrap_or(folder_id))
        };

        let mut subtree = vec![root_id];
        if let Some(root) = self.folders.get(&root_id) {
            subtree.extend(root.child_folders.iter().copied());
        }

        if pinned {
            for fid in subtree {
                let grouped_tabs = {
                    let Some(folder) = self.folders.get_mut(&fid) else {
                        continue;
                    };
                    folder.kind = FolderKind::Pinned;
                    std::mem::take(&mut folder.tabs)
                };
                for tid in grouped_tabs {
                    if let Some(tab) = self.tabs.get_mut(&tid) {
                        tab.folder_id = None;
                    }
                    if self.tabs.contains_key(&tid) {
                        let _ = self.pin_tab(tid, Some(fid))?;
                    }
                }
            }
        } else {
            let target_window = match scope {
                OrgScope::Window(wid) => self.windows.contains_key(&wid).then_some(wid),
                OrgScope::Workspace(ws_id) => self.window_order.iter().copied().find(|wid| {
                    self.windows
                        .get(wid)
                        .is_some_and(|w| !w.is_private() && w.workspace_id == Some(ws_id))
                }),
            };

            for fid in subtree {
                let pin_ids = {
                    let Some(folder) = self.folders.get_mut(&fid) else {
                        continue;
                    };
                    folder.kind = FolderKind::Dynamic;
                    folder.pins.clone()
                };
                for pid in pin_ids {
                    let Some((live_tab, title, current_url, profile_id)) =
                        self.pins.get(&pid).map(|p| {
                            (
                                p.tab_id,
                                p.title.clone(),
                                p.current_url.clone(),
                                p.profile_id,
                            )
                        })
                    else {
                        continue;
                    };
                    let _ = self.unpin(pid)?;
                    let grouped_tid = if let Some(tid) = live_tab
                        && self.tabs.contains_key(&tid)
                    {
                        Some(tid)
                    } else if let Some(wid) = target_window {
                        self.restore_cold_tab(wid, current_url, title, Some(profile_id))
                            .ok()
                    } else {
                        None
                    };
                    if let Some(tid) = grouped_tid {
                        if let Some(tab) = self.tabs.get_mut(&tid) {
                            tab.folder_id = Some(fid);
                        }
                        if let Some(folder) = self.folders.get_mut(&fid)
                            && !folder.tabs.contains(&tid)
                        {
                            folder.tabs.push(tid);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Dissolve `folder_id` (and any depth-2 child folders) WITHOUT closing any live tabs:
    /// grouped tabs become ungrouped open tabs and live pins become ordinary open tabs.
    pub fn ungroup_folder(&mut self, folder_id: FolderId) -> Result<(), CoreError> {
        self.delete_folder(folder_id)
    }

    pub fn delete_folder(&mut self, folder_id: FolderId) -> Result<(), CoreError> {
        let (scope, parent_id) = {
            let f = self
                .folders
                .get(&folder_id)
                .ok_or(CoreError::UnknownFolder(folder_id))?;
            (f.scope, f.parent_folder_id)
        };
        if let Some(pid) = parent_id {
            if let Some(p) = self.folders.get_mut(&pid) {
                p.child_folders.retain(|&id| id != folder_id);
            }
        } else if let Some(list) = self.top_level_folders.get_mut(&scope) {
            list.retain(|&id| id != folder_id);
        }
        self.remove_folder_tree_unchecked(folder_id);
        Ok(())
    }

    fn remove_folder_tree_unchecked(&mut self, folder_id: FolderId) {
        if let Some(folder) = self.folders.remove(&folder_id) {
            for child_id in folder.child_folders {
                self.remove_folder_tree_unchecked(child_id);
            }
            for tab_id in folder.tabs {
                if let Some(tab) = self.tabs.get_mut(&tab_id)
                    && tab.folder_id == Some(folder_id)
                {
                    tab.folder_id = None;
                }
            }
            for pin_id in folder.pins {
                if let Some(pin) = self.pins.remove(&pin_id)
                    && let Some(tab_id) = pin.tab_id
                    && let Some(tab) = self.tabs.get_mut(&tab_id)
                {
                    tab.pin_id = None;
                }
            }
        }
    }

    fn is_folder_descendant(&self, candidate: FolderId, ancestor: FolderId) -> bool {
        let mut cursor = self
            .folders
            .get(&candidate)
            .and_then(|f| f.parent_folder_id);
        while let Some(pid) = cursor {
            if pid == ancestor {
                return true;
            }
            cursor = self.folders.get(&pid).and_then(|f| f.parent_folder_id);
        }
        false
    }

    /// Restore a cold folder hierarchy (`0 MiB` metadata, zero engine views created).
    ///
    /// Atomically validates depth `<= 2` and all profile references before mutating.
    pub fn restore_cold_folder(
        &mut self,
        scope: OrgScope,
        spec: &ColdFolderRestoreSpec,
    ) -> Result<ColdFolderRestoreResult, CoreError> {
        self.validate_org_scope(scope)?;
        self.validate_cold_folder_spec(spec, 1)?;

        let mut all_folder_ids = Vec::new();
        let mut created_pin_ids = Vec::new();
        let root_folder_id = self.insert_cold_folder_recursive(
            scope,
            None,
            spec,
            &mut all_folder_ids,
            &mut created_pin_ids,
        )?;
        Ok(ColdFolderRestoreResult {
            root_folder_id,
            all_folder_ids,
            created_pin_ids,
        })
    }

    fn validate_cold_folder_spec(
        &self,
        spec: &ColdFolderRestoreSpec,
        depth: u8,
    ) -> Result<(), CoreError> {
        if depth > MAX_FOLDER_DEPTH {
            return Err(CoreError::FolderDepthExceeded {
                max_depth: MAX_FOLDER_DEPTH,
            });
        }
        if spec.title.trim().is_empty() {
            return Err(CoreError::InvalidName(
                "folder title cannot be empty".into(),
            ));
        }
        for pin in &spec.pins {
            self.require_human_profile(pin.profile_id)?;
        }
        for child in &spec.child_folders {
            self.validate_cold_folder_spec(child, depth + 1)?;
        }
        Ok(())
    }

    fn insert_cold_folder_recursive(
        &mut self,
        scope: OrgScope,
        parent: Option<FolderId>,
        spec: &ColdFolderRestoreSpec,
        all_folders: &mut Vec<FolderId>,
        all_pins: &mut Vec<PinId>,
    ) -> Result<FolderId, CoreError> {
        let folder_id =
            self.create_folder(scope, parent, spec.title.clone(), spec.kind, spec.collapsed)?;
        all_folders.push(folder_id);
        for pin_spec in &spec.pins {
            let pin_id = self.add_pin(
                scope,
                Some(folder_id),
                pin_spec.title.clone(),
                pin_spec.home_url.clone(),
                pin_spec.profile_id,
            )?;
            if let Some(current) = &pin_spec.current_url
                && let Some(pin) = self.pins.get_mut(&pin_id)
            {
                pin.current_url = current.clone();
            }
            all_pins.push(pin_id);
        }
        for child in &spec.child_folders {
            self.insert_cold_folder_recursive(
                scope,
                Some(folder_id),
                child,
                all_folders,
                all_pins,
            )?;
        }
        Ok(folder_id)
    }

    /// Add a cold persistent pin (`home_url == current_url`, `tab_id: None`).
    pub fn add_pin(
        &mut self,
        scope: OrgScope,
        folder_id: Option<FolderId>,
        title: impl Into<String>,
        home_url: impl Into<String>,
        profile_id: ProfileId,
    ) -> Result<PinId, CoreError> {
        self.validate_org_scope(scope)?;
        self.require_human_profile(profile_id)?;
        if let Some(fid) = folder_id {
            let folder = self
                .folders
                .get(&fid)
                .ok_or(CoreError::UnknownFolder(fid))?;
            if folder.scope != scope {
                return Err(CoreError::ScopeMismatch {
                    expected: scope.to_string(),
                    actual: folder.scope.to_string(),
                });
            }
        }
        let home_url = home_url.into();
        let id = self.next_pin_id();
        self.pins.insert(
            id,
            Pin {
                id,
                scope,
                folder_id,
                title: title.into(),
                home_url: home_url.clone(),
                current_url: home_url,
                profile_id,
                tab_id: None,
            },
        );
        if let Some(fid) = folder_id {
            if let Some(f) = self.folders.get_mut(&fid) {
                f.pins.push(id);
            }
        } else {
            self.top_level_pins.entry(scope).or_default().push(id);
        }
        Ok(id)
    }

    /// Pin an existing open tab (top-level or inside a folder).
    pub fn pin_tab(
        &mut self,
        tab_id: TabId,
        folder_id: Option<FolderId>,
    ) -> Result<PinId, CoreError> {
        let (window_id, profile_id, title, current_url, is_private, existing_pin) = {
            let tab = self
                .tabs
                .get(&tab_id)
                .ok_or(CoreError::UnknownTab(tab_id))?;
            (
                tab.window_id,
                tab.profile_id,
                tab.title.clone(),
                tab.current_url.clone(),
                tab.is_private,
                tab.pin_id,
            )
        };
        if is_private {
            return Err(CoreError::PrivacyBoundaryViolation {
                tab_id,
                target_window_id: window_id,
            });
        }
        if let Some(pid) = existing_pin {
            if let Some(fid) = folder_id {
                self.move_pin(pid, Some(fid))?;
            }
            return Ok(pid);
        }
        if let Some(old_fid) = self.tabs.get(&tab_id).and_then(|t| t.folder_id) {
            if let Some(f) = self.folders.get_mut(&old_fid) {
                f.tabs.retain(|&id| id != tab_id);
            }
            if let Some(tab) = self.tabs.get_mut(&tab_id) {
                tab.folder_id = None;
            }
        }
        let scope = self.org_scope_for_window(window_id)?;
        let pin_id = self.add_pin(scope, folder_id, title, current_url, profile_id)?;
        if let Some(pin) = self.pins.get_mut(&pin_id) {
            pin.tab_id = Some(tab_id);
        }
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.pin_id = Some(pin_id);
        }
        Ok(pin_id)
    }

    /// Remove a pin, leaving any linked live tab as an ordinary open tab.
    pub fn unpin(&mut self, pin_id: PinId) -> Result<Option<TabId>, CoreError> {
        let pin = self
            .pins
            .remove(&pin_id)
            .ok_or(CoreError::UnknownPin(pin_id))?;
        if let Some(fid) = pin.folder_id {
            if let Some(f) = self.folders.get_mut(&fid) {
                f.pins.retain(|&id| id != pin_id);
            }
        } else if let Some(list) = self.top_level_pins.get_mut(&pin.scope) {
            list.retain(|&id| id != pin_id);
        }
        if let Some(tab_id) = pin.tab_id
            && let Some(tab) = self.tabs.get_mut(&tab_id)
        {
            tab.pin_id = None;
        }
        Ok(pin.tab_id)
    }

    /// Move a pin into `target_folder` (`None` = top-level pin in the same scope).
    pub fn move_pin(
        &mut self,
        pin_id: PinId,
        target_folder: Option<FolderId>,
    ) -> Result<(), CoreError> {
        let (scope, old_folder) = {
            let pin = self
                .pins
                .get(&pin_id)
                .ok_or(CoreError::UnknownPin(pin_id))?;
            (pin.scope, pin.folder_id)
        };
        if old_folder == target_folder {
            return Ok(());
        }
        if let Some(fid) = target_folder {
            let folder = self
                .folders
                .get(&fid)
                .ok_or(CoreError::UnknownFolder(fid))?;
            if folder.scope != scope {
                return Err(CoreError::ScopeMismatch {
                    expected: scope.to_string(),
                    actual: folder.scope.to_string(),
                });
            }
        }
        if let Some(old_fid) = old_folder {
            if let Some(f) = self.folders.get_mut(&old_fid) {
                f.pins.retain(|&id| id != pin_id);
            }
        } else if let Some(list) = self.top_level_pins.get_mut(&scope) {
            list.retain(|&id| id != pin_id);
        }
        if let Some(new_fid) = target_folder {
            if let Some(f) = self.folders.get_mut(&new_fid) {
                f.pins.push(pin_id);
            }
        } else {
            self.top_level_pins.entry(scope).or_default().push(pin_id);
        }
        if let Some(pin) = self.pins.get_mut(&pin_id) {
            pin.folder_id = target_folder;
        }
        Ok(())
    }

    /// Update a pin's saved `home_url` independently of its `current_url`.
    pub fn set_pin_home(
        &mut self,
        pin_id: PinId,
        new_home_url: impl Into<String>,
    ) -> Result<(), CoreError> {
        let pin = self
            .pins
            .get_mut(&pin_id)
            .ok_or(CoreError::UnknownPin(pin_id))?;
        pin.home_url = new_home_url.into();
        Ok(())
    }

    /// Reset a pin's `current_url` back to its saved `home_url`, navigating any
    /// linked live tab when an engine is provided.
    pub fn reset_pin<'e>(
        &mut self,
        pin_id: PinId,
        engine: Option<&mut (dyn Engine + 'e)>,
    ) -> Result<(), CoreError> {
        let (home_url, tab_id) = {
            let pin = self
                .pins
                .get_mut(&pin_id)
                .ok_or(CoreError::UnknownPin(pin_id))?;
            pin.current_url = pin.home_url.clone();
            (pin.home_url.clone(), pin.tab_id)
        };
        if let Some(tid) = tab_id {
            if let Some(tab) = self.tabs.get_mut(&tid) {
                tab.current_url = home_url.clone();
            }
            if let Some(eng) = engine
                && self.tabs.get(&tid).and_then(|t| t.view_id).is_some()
            {
                self.navigate_tab(tid, home_url, eng)?;
            }
        }
        Ok(())
    }

    /// Reset every pin inside `folder_id` (and any depth-2 child folders) to
    /// its saved `home_url`.
    pub fn reset_folder_pins<'e>(
        &mut self,
        folder_id: FolderId,
        mut engine: Option<&mut (dyn Engine + 'e)>,
    ) -> Result<Vec<PinId>, CoreError> {
        if !self.folders.contains_key(&folder_id) {
            return Err(CoreError::UnknownFolder(folder_id));
        }
        let mut pin_ids = Vec::new();
        self.collect_folder_pin_ids(folder_id, &mut pin_ids);
        for &pid in &pin_ids {
            self.reset_pin(pid, engine.as_deref_mut())?;
        }
        Ok(pin_ids)
    }

    fn collect_folder_pin_ids(&self, folder_id: FolderId, out: &mut Vec<PinId>) {
        if let Some(folder) = self.folders.get(&folder_id) {
            out.extend_from_slice(&folder.pins);
            for &child in &folder.child_folders {
                self.collect_folder_pin_ids(child, out);
            }
        }
    }

    /// Activate a pin inside `window_id`: wakes a cold pin into a live tab in
    /// its bound profile, or focuses its existing tab.
    pub fn activate_pin(
        &mut self,
        pin_id: PinId,
        window_id: WindowId,
        engine: &mut dyn Engine,
    ) -> Result<TabId, CoreError> {
        let (existing_tab, current_url, title, profile_id) = {
            let pin = self
                .pins
                .get(&pin_id)
                .ok_or(CoreError::UnknownPin(pin_id))?;
            (
                pin.tab_id,
                pin.current_url.clone(),
                pin.title.clone(),
                pin.profile_id,
            )
        };
        if let Some(tid) = existing_tab
            && self.tabs.contains_key(&tid)
        {
            self.activate_tab(tid, engine)?;
            return Ok(tid);
        }
        let tab_id = self.open_tab(
            window_id,
            current_url,
            OpenTabOptions {
                profile_override: Some(profile_id),
                activate: true,
                title: Some(title),
                ..OpenTabOptions::default()
            },
            engine,
        )?;
        if let Some(pin) = self.pins.get_mut(&pin_id) {
            pin.tab_id = Some(tab_id);
        }
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.pin_id = Some(pin_id);
        }
        Ok(tab_id)
    }

    // -------------------------------------------------------------------------
    // Global Pins (profile-bound, bounded)
    // -------------------------------------------------------------------------

    /// Add a bounded, profile-bound Global Pin (`Main` by default).
    pub fn add_global_pin(
        &mut self,
        title: impl Into<String>,
        home_url: impl Into<String>,
        profile_id: Option<ProfileId>,
    ) -> Result<PinId, CoreError> {
        if self.global_pins.len() >= self.config.global_pins_max {
            return Err(CoreError::GlobalPinLimitReached {
                max: self.config.global_pins_max,
            });
        }
        let pid = profile_id.unwrap_or(self.default_profile_id);
        self.require_human_profile(pid)?;
        let home_url = home_url.into();
        let id = self.next_pin_id();
        self.global_pins.push(GlobalPin {
            id,
            profile_id: pid,
            title: title.into(),
            home_url: home_url.clone(),
            current_url: home_url,
            tab_id: None,
        });
        Ok(id)
    }

    pub fn remove_global_pin(&mut self, pin_id: PinId) -> Result<(), CoreError> {
        let Some(pos) = self.global_pins.iter().position(|g| g.id == pin_id) else {
            return Err(CoreError::UnknownPin(pin_id));
        };
        let removed = self.global_pins.remove(pos);
        if let Some(tab_id) = removed.tab_id
            && let Some(tab) = self.tabs.get_mut(&tab_id)
        {
            tab.global_pin_id = None;
        }
        Ok(())
    }

    pub fn reorder_global_pin(&mut self, pin_id: PinId, new_index: usize) -> Result<(), CoreError> {
        let Some(old_idx) = self.global_pins.iter().position(|g| g.id == pin_id) else {
            return Err(CoreError::UnknownPin(pin_id));
        };
        let clamped = new_index.min(self.global_pins.len().saturating_sub(1));
        let item = self.global_pins.remove(old_idx);
        self.global_pins.insert(clamped, item);
        Ok(())
    }

    pub fn set_global_pin_profile(
        &mut self,
        pin_id: PinId,
        profile_id: ProfileId,
    ) -> Result<(), CoreError> {
        self.require_human_profile(profile_id)?;
        let gpin = self
            .global_pins
            .iter_mut()
            .find(|g| g.id == pin_id)
            .ok_or(CoreError::UnknownPin(pin_id))?;
        gpin.profile_id = profile_id;
        Ok(())
    }

    pub fn reset_global_pin<'e>(
        &mut self,
        pin_id: PinId,
        engine: Option<&mut (dyn Engine + 'e)>,
    ) -> Result<(), CoreError> {
        let (home_url, tab_id) = {
            let gpin = self
                .global_pins
                .iter_mut()
                .find(|g| g.id == pin_id)
                .ok_or(CoreError::UnknownPin(pin_id))?;
            gpin.current_url = gpin.home_url.clone();
            (gpin.home_url.clone(), gpin.tab_id)
        };
        if let Some(tid) = tab_id {
            if let Some(tab) = self.tabs.get_mut(&tid) {
                tab.current_url = home_url.clone();
            }
            if let Some(eng) = engine
                && self.tabs.get(&tid).and_then(|t| t.view_id).is_some()
            {
                self.navigate_tab(tid, home_url, eng)?;
            }
        }
        Ok(())
    }

    /// Activate a Global Pin from `window_id` — ALWAYS opens in the Global Pin's
    /// bound `profile_id` regardless of `window_id`'s workspace profile.
    pub fn activate_global_pin(
        &mut self,
        pin_id: PinId,
        window_id: WindowId,
        engine: &mut dyn Engine,
    ) -> Result<TabId, CoreError> {
        let (existing_tab, current_url, title, profile_id) = {
            let gpin = self
                .global_pins
                .iter()
                .find(|g| g.id == pin_id)
                .ok_or(CoreError::UnknownPin(pin_id))?;
            (
                gpin.tab_id,
                gpin.current_url.clone(),
                gpin.title.clone(),
                gpin.profile_id,
            )
        };
        if let Some(tid) = existing_tab
            && self.tabs.contains_key(&tid)
        {
            self.activate_tab(tid, engine)?;
            return Ok(tid);
        }
        let tab_id = self.open_tab(
            window_id,
            current_url,
            OpenTabOptions {
                profile_override: Some(profile_id),
                activate: true,
                title: Some(title),
                ..OpenTabOptions::default()
            },
            engine,
        )?;
        if let Some(gpin) = self.global_pins.iter_mut().find(|g| g.id == pin_id) {
            gpin.tab_id = Some(tab_id);
        }
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.global_pin_id = Some(pin_id);
        }
        Ok(tab_id)
    }

    fn validate_org_scope(&self, scope: OrgScope) -> Result<(), CoreError> {
        match scope {
            OrgScope::Workspace(ws_id) => {
                if !self.workspaces.contains_key(&ws_id) {
                    return Err(CoreError::UnknownWorkspace(ws_id));
                }
            }
            OrgScope::Window(win_id) => {
                if !self.windows.contains_key(&win_id) {
                    return Err(CoreError::UnknownWindow(win_id));
                }
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Quick Stash & Atomic Undoable Organization Transactions
    // -------------------------------------------------------------------------

    #[must_use]
    pub fn undo_stack(&self) -> &[OrgTransaction] {
        &self.undo_stack
    }

    /// Manually stash all eligible ordinary (non-pinned, non-protected) tabs in
    /// `window_id` into a collapsed `FolderKind::Stashed` folder and record an
    /// atomic undo transaction (`docs/organization.md` §3).
    pub fn quick_stash<'e>(
        &mut self,
        window_id: WindowId,
        label: Option<String>,
        engine: Option<&mut (dyn Engine + 'e)>,
    ) -> Result<StashOutcome, CoreError> {
        let mut inverse_ops = Vec::new();
        let executed =
            self.execute_quick_stash(window_id, label.clone(), engine, &mut inverse_ops)?;
        let batch_id =
            self.push_transaction(label.unwrap_or_else(|| "Quick Stash".into()), inverse_ops);
        Ok(StashOutcome {
            batch_id,
            folder_id: executed.folder_id,
            stashed_tabs: executed.stashed_tabs,
            skipped_protected: executed.skipped_protected,
        })
    }

    /// Atomically apply (or dry-run) a batch of organization operations.
    ///
    /// If any operation fails, zero state changes are committed. On success
    /// (with `dry_run = false`), pushes a single atomic undo transaction onto
    /// `undo_stack`.
    pub fn apply_organization_batch<'e>(
        &mut self,
        label: impl Into<String>,
        ops: &[OrgOp],
        dry_run: bool,
        mut engine: Option<&mut (dyn Engine + 'e)>,
    ) -> Result<BatchOutcome, CoreError> {
        // Validate every operation against a scratch clone first so failures
        // never leak partial mutations or engine side effects.
        let mut scratch = self.clone();
        let mut preview_outcome = BatchOutcome {
            batch_id: None,
            dry_run,
            ..BatchOutcome::default()
        };
        let mut preview_inverse = Vec::new();
        for op in ops {
            scratch.execute_org_op(op, None, &mut preview_outcome, &mut preview_inverse)?;
        }
        if dry_run {
            return Ok(preview_outcome);
        }

        let mut outcome = BatchOutcome {
            batch_id: None,
            dry_run: false,
            ..BatchOutcome::default()
        };
        let mut inverse_ops = Vec::new();
        for op in ops {
            self.execute_org_op(op, engine.as_deref_mut(), &mut outcome, &mut inverse_ops)?;
        }
        let batch_id = self.push_transaction(label.into(), inverse_ops);
        outcome.batch_id = Some(batch_id);
        Ok(outcome)
    }

    /// Atomically validate and apply a batch of [`OrgBatchStep`] operations
    /// supporting intra-batch folder references (`ref_name`) in one undoable transaction.
    pub fn apply_organization_steps<'e>(
        &mut self,
        label: impl Into<String>,
        steps: &[OrgBatchStep],
        dry_run: bool,
        mut engine: Option<&mut (dyn Engine + 'e)>,
    ) -> Result<(BatchOutcome, BTreeMap<String, FolderId>), CoreError> {
        let mut scratch = self.clone();
        let mut preview_outcome = BatchOutcome {
            batch_id: None,
            dry_run,
            ..BatchOutcome::default()
        };
        let mut preview_inverse = Vec::new();
        let mut preview_refs = BTreeMap::new();
        for step in steps {
            scratch.execute_org_step(
                step,
                None,
                &mut preview_outcome,
                &mut preview_inverse,
                &mut preview_refs,
            )?;
        }
        if dry_run {
            return Ok((preview_outcome, preview_refs));
        }

        let mut outcome = BatchOutcome {
            batch_id: None,
            dry_run: false,
            ..BatchOutcome::default()
        };
        let mut inverse_ops = Vec::new();
        let mut refs = BTreeMap::new();
        for step in steps {
            self.execute_org_step(
                step,
                engine.as_deref_mut(),
                &mut outcome,
                &mut inverse_ops,
                &mut refs,
            )?;
        }
        let batch_id = self.push_transaction(label.into(), inverse_ops);
        outcome.batch_id = Some(batch_id);
        Ok((outcome, refs))
    }

    fn resolve_step_folder_ref(
        folder_id: Option<FolderId>,
        folder_ref: Option<&str>,
        refs: &BTreeMap<String, FolderId>,
    ) -> Result<FolderId, CoreError> {
        if let Some(id) = folder_id {
            return Ok(id);
        }
        if let Some(name) = folder_ref {
            if let Some(&id) = refs.get(name) {
                return Ok(id);
            }
            return Err(CoreError::InvalidName(format!(
                "unknown intra-batch folder ref '{name}'"
            )));
        }
        Err(CoreError::InvalidName("missing folder_id".into()))
    }

    fn execute_org_step<'e>(
        &mut self,
        step: &OrgBatchStep,
        engine: Option<&mut (dyn Engine + 'e)>,
        outcome: &mut BatchOutcome,
        inverse_ops: &mut Vec<InverseOrgOp>,
        refs: &mut BTreeMap<String, FolderId>,
    ) -> Result<(), CoreError> {
        match step {
            OrgBatchStep::CreateFolder {
                scope,
                parent_folder_id,
                parent_ref,
                title,
                kind,
                collapsed,
                ref_name,
            } => {
                let resolved_parent = if parent_folder_id.is_some() || parent_ref.is_some() {
                    Some(Self::resolve_step_folder_ref(
                        *parent_folder_id,
                        parent_ref.as_deref(),
                        refs,
                    )?)
                } else {
                    None
                };
                if let Some(name) = ref_name
                    && (name.trim().is_empty() || refs.contains_key(name))
                {
                    return Err(CoreError::InvalidName(format!(
                        "invalid or duplicate folder ref '{name}'"
                    )));
                }
                let before = outcome.created_folders.len();
                self.execute_org_op(
                    &OrgOp::CreateFolder {
                        scope: *scope,
                        parent_folder_id: resolved_parent,
                        title: title.clone(),
                        kind: *kind,
                        collapsed: *collapsed,
                    },
                    engine,
                    outcome,
                    inverse_ops,
                )?;
                if let Some(name) = ref_name
                    && let Some(&fid) = outcome.created_folders.get(before)
                {
                    refs.insert(name.clone(), fid);
                }
            }
            OrgBatchStep::RenameFolder {
                folder_id,
                folder_ref,
                new_title,
            } => {
                let fid = Self::resolve_step_folder_ref(*folder_id, folder_ref.as_deref(), refs)?;
                self.execute_org_op(
                    &OrgOp::RenameFolder {
                        folder_id: fid,
                        new_title: new_title.clone(),
                    },
                    engine,
                    outcome,
                    inverse_ops,
                )?;
            }
            OrgBatchStep::MoveFolder {
                folder_id,
                folder_ref,
                new_parent,
                new_parent_ref,
            } => {
                let fid = Self::resolve_step_folder_ref(*folder_id, folder_ref.as_deref(), refs)?;
                let parent = if new_parent.is_some() || new_parent_ref.is_some() {
                    Some(Self::resolve_step_folder_ref(
                        *new_parent,
                        new_parent_ref.as_deref(),
                        refs,
                    )?)
                } else {
                    None
                };
                self.execute_org_op(
                    &OrgOp::MoveFolder {
                        folder_id: fid,
                        new_parent: parent,
                    },
                    engine,
                    outcome,
                    inverse_ops,
                )?;
            }
            OrgBatchStep::ReorderFolder {
                folder_id,
                folder_ref,
                new_index,
            } => {
                let fid = Self::resolve_step_folder_ref(*folder_id, folder_ref.as_deref(), refs)?;
                self.execute_org_op(
                    &OrgOp::ReorderFolder {
                        folder_id: fid,
                        new_index: *new_index,
                    },
                    engine,
                    outcome,
                    inverse_ops,
                )?;
            }
            OrgBatchStep::ToggleFolder {
                folder_id,
                folder_ref,
                collapsed,
            } => {
                let fid = Self::resolve_step_folder_ref(*folder_id, folder_ref.as_deref(), refs)?;
                self.execute_org_op(
                    &OrgOp::ToggleFolder {
                        folder_id: fid,
                        collapsed: *collapsed,
                    },
                    engine,
                    outcome,
                    inverse_ops,
                )?;
            }
            OrgBatchStep::MoveTabToFolder {
                tab_id,
                target_folder,
                target_folder_ref,
            } => {
                let target = if target_folder.is_some() || target_folder_ref.is_some() {
                    Some(Self::resolve_step_folder_ref(
                        *target_folder,
                        target_folder_ref.as_deref(),
                        refs,
                    )?)
                } else {
                    None
                };
                self.execute_org_op(
                    &OrgOp::MoveTabToFolder {
                        tab_id: *tab_id,
                        target_folder: target,
                    },
                    engine,
                    outcome,
                    inverse_ops,
                )?;
            }
            OrgBatchStep::ReorderTab {
                window_id,
                tab_id,
                new_index,
            } => {
                self.execute_org_op(
                    &OrgOp::ReorderTab {
                        window_id: *window_id,
                        tab_id: *tab_id,
                        new_index: *new_index,
                    },
                    engine,
                    outcome,
                    inverse_ops,
                )?;
            }
            OrgBatchStep::Raw(op) => {
                self.execute_org_op(op, engine, outcome, inverse_ops)?;
            }
        }
        Ok(())
    }

    /// Undo the most recent atomic organization transaction (`Ctrl+Z`).
    pub fn undo_last_organization(&mut self) -> Result<BatchId, CoreError> {
        let tx = self.undo_stack.pop().ok_or(CoreError::NothingToUndo)?;
        let batch_id = tx.batch_id;
        self.apply_inverse_ops(tx.inverse_ops)?;
        Ok(batch_id)
    }

    /// Undo a specific atomic organization transaction by [`BatchId`].
    pub fn undo_organization(&mut self, batch_id: BatchId) -> Result<(), CoreError> {
        let Some(pos) = self.undo_stack.iter().position(|t| t.batch_id == batch_id) else {
            return Err(CoreError::UnknownBatch(batch_id));
        };
        let tx = self.undo_stack.remove(pos);
        self.apply_inverse_ops(tx.inverse_ops)
    }

    fn push_transaction(&mut self, label: String, inverse_ops: Vec<InverseOrgOp>) -> BatchId {
        let batch_id = self.next_batch_id();
        self.undo_stack.push(OrgTransaction {
            batch_id,
            label,
            created_at_ms: self.now_wall_ms(),
            inverse_ops,
        });
        while self.undo_stack.len() > self.config.max_undo_batches {
            self.undo_stack.remove(0);
        }
        batch_id
    }

    fn execute_org_op<'e>(
        &mut self,
        op: &OrgOp,
        engine: Option<&mut (dyn Engine + 'e)>,
        outcome: &mut BatchOutcome,
        inverse_ops: &mut Vec<InverseOrgOp>,
    ) -> Result<(), CoreError> {
        match op {
            OrgOp::CreateFolder {
                scope,
                parent_folder_id,
                title,
                kind,
                collapsed,
            } => {
                let id = self.create_folder(
                    *scope,
                    *parent_folder_id,
                    title.clone(),
                    *kind,
                    *collapsed,
                )?;
                outcome.created_folders.push(id);
                inverse_ops.push(InverseOrgOp::RemoveCreatedFolder { folder_id: id });
            }
            OrgOp::RenameFolder {
                folder_id,
                new_title,
            } => {
                let old_title = self
                    .folders
                    .get(folder_id)
                    .ok_or(CoreError::UnknownFolder(*folder_id))?
                    .title
                    .clone();
                self.rename_folder(*folder_id, new_title.clone())?;
                inverse_ops.push(InverseOrgOp::RestoreFolderTitle {
                    folder_id: *folder_id,
                    old_title,
                });
            }
            OrgOp::MoveFolder {
                folder_id,
                new_parent,
            } => {
                let (scope, old_parent) = {
                    let f = self
                        .folders
                        .get(folder_id)
                        .ok_or(CoreError::UnknownFolder(*folder_id))?;
                    (f.scope, f.parent_folder_id)
                };
                let old_index = self.folder_index_in_parent(*folder_id, scope, old_parent);
                self.move_folder(*folder_id, *new_parent)?;
                inverse_ops.push(InverseOrgOp::RestoreFolderParent {
                    folder_id: *folder_id,
                    old_parent,
                    old_index,
                });
            }
            OrgOp::ReorderFolder {
                folder_id,
                new_index,
            } => {
                let (scope, parent) = {
                    let f = self
                        .folders
                        .get(folder_id)
                        .ok_or(CoreError::UnknownFolder(*folder_id))?;
                    (f.scope, f.parent_folder_id)
                };
                let old_index = self.folder_index_in_parent(*folder_id, scope, parent);
                self.reorder_folder(*folder_id, *new_index)?;
                inverse_ops.push(InverseOrgOp::RestoreFolderOrder {
                    folder_id: *folder_id,
                    scope,
                    parent,
                    old_index,
                });
            }
            OrgOp::ToggleFolder {
                folder_id,
                collapsed,
            } => {
                let old_collapsed = self
                    .folders
                    .get(folder_id)
                    .ok_or(CoreError::UnknownFolder(*folder_id))?
                    .collapsed;
                self.set_folder_collapsed(*folder_id, *collapsed)?;
                inverse_ops.push(InverseOrgOp::RestoreFolderCollapsed {
                    folder_id: *folder_id,
                    old_collapsed,
                });
            }
            OrgOp::DeleteFolder { folder_id } => {
                let mut folders = Vec::new();
                let mut pins = Vec::new();
                self.snapshot_folder_tree(*folder_id, &mut folders, &mut pins)?;
                self.delete_folder(*folder_id)?;
                inverse_ops.push(InverseOrgOp::RestoreDeletedFolder { folders, pins });
            }
            OrgOp::MoveTabToFolder {
                tab_id,
                target_folder,
            } => {
                let (old_folder, old_pin_id) = {
                    let tab = self
                        .tabs
                        .get(tab_id)
                        .ok_or(CoreError::UnknownTab(*tab_id))?;
                    (tab.folder_id, tab.pin_id)
                };
                let old_folder_index = old_folder.and_then(|fid| {
                    self.folders
                        .get(&fid)
                        .and_then(|f| f.tabs.iter().position(|&id| id == *tab_id))
                });
                let old_pin = old_pin_id.and_then(|pid| {
                    let pin = self.pins.get(&pid)?.clone();
                    let idx = self.pin_index_in_container(pid, pin.scope, pin.folder_id);
                    Some((pin, idx))
                });
                self.move_tab_to_folder(*tab_id, *target_folder)?;
                let new_pin_id = self.tabs.get(tab_id).and_then(|t| t.pin_id);
                let created_pin_id = new_pin_id.filter(|pid| Some(*pid) != old_pin_id);
                if let Some(pid) = created_pin_id {
                    outcome.created_pins.push(pid);
                }
                inverse_ops.push(InverseOrgOp::RestoreTabFolder {
                    tab_id: *tab_id,
                    old_folder,
                    old_folder_index,
                    old_pin,
                    created_pin_id,
                });
            }
            OrgOp::AddPin {
                scope,
                folder_id,
                title,
                home_url,
                profile_id,
            } => {
                let id = self.add_pin(
                    *scope,
                    *folder_id,
                    title.clone(),
                    home_url.clone(),
                    *profile_id,
                )?;
                outcome.created_pins.push(id);
                inverse_ops.push(InverseOrgOp::RemoveCreatedPin { pin_id: id });
            }
            OrgOp::RemovePin { pin_id } => {
                let pin = self
                    .pins
                    .get(pin_id)
                    .ok_or(CoreError::UnknownPin(*pin_id))?
                    .clone();
                let old_index = self.pin_index_in_container(*pin_id, pin.scope, pin.folder_id);
                self.unpin(*pin_id)?;
                inverse_ops.push(InverseOrgOp::RestoreRemovedPin { pin, old_index });
            }
            OrgOp::MovePin {
                pin_id,
                target_folder,
            } => {
                let (scope, old_folder) = {
                    let pin = self
                        .pins
                        .get(pin_id)
                        .ok_or(CoreError::UnknownPin(*pin_id))?;
                    (pin.scope, pin.folder_id)
                };
                let old_index = self.pin_index_in_container(*pin_id, scope, old_folder);
                self.move_pin(*pin_id, *target_folder)?;
                inverse_ops.push(InverseOrgOp::RestorePinFolder {
                    pin_id: *pin_id,
                    old_folder,
                    old_index,
                });
            }
            OrgOp::PinTab { tab_id, folder_id } => {
                let pin_id = self.pin_tab(*tab_id, *folder_id)?;
                outcome.created_pins.push(pin_id);
                inverse_ops.push(InverseOrgOp::UndoPinTab {
                    pin_id,
                    tab_id: *tab_id,
                });
            }
            OrgOp::UnpinTab { pin_id } => {
                let pin = self
                    .pins
                    .get(pin_id)
                    .ok_or(CoreError::UnknownPin(*pin_id))?
                    .clone();
                let old_index = self.pin_index_in_container(*pin_id, pin.scope, pin.folder_id);
                let tab_id = self.unpin(*pin_id)?;
                inverse_ops.push(InverseOrgOp::UndoUnpinTab {
                    pin,
                    old_index,
                    tab_id,
                });
            }
            OrgOp::ReorderTab {
                window_id,
                tab_id,
                new_index,
            } => {
                let old_index = self
                    .windows
                    .get(window_id)
                    .ok_or(CoreError::UnknownWindow(*window_id))?
                    .tab_index(*tab_id)
                    .ok_or(CoreError::TabNotInWindow {
                        tab_id: *tab_id,
                        window_id: *window_id,
                    })?;
                self.reorder_tab(*window_id, *tab_id, *new_index)?;
                inverse_ops.push(InverseOrgOp::RestoreTabOrder {
                    window_id: *window_id,
                    tab_id: *tab_id,
                    old_index,
                });
            }
            OrgOp::QuickStash { window_id, label } => {
                let executed =
                    self.execute_quick_stash(*window_id, label.clone(), engine, inverse_ops)?;
                outcome.created_folders.push(executed.folder_id);
                outcome.stashed_tabs.extend(executed.stashed_tabs);
                outcome.skipped_protected.extend(executed.skipped_protected);
            }
        }
        Ok(())
    }

    fn execute_quick_stash<'e>(
        &mut self,
        window_id: WindowId,
        label: Option<String>,
        mut engine: Option<&mut (dyn Engine + 'e)>,
        inverse_ops: &mut Vec<InverseOrgOp>,
    ) -> Result<ExecutedStash, CoreError> {
        let (is_private, ordered_tabs, scope, protect_splits) = {
            let win = self
                .windows
                .get(&window_id)
                .ok_or(CoreError::UnknownWindow(window_id))?;
            let scope = self.org_scope_for_window(window_id)?;
            let protect_splits = win
                .workspace_id
                .and_then(|ws_id| self.workspaces.get(&ws_id))
                .and_then(|ws| ws.cleanup_override.as_ref())
                .unwrap_or(&self.config.cleanup)
                .protect_splits;
            (win.is_private(), win.tabs.clone(), scope, protect_splits)
        };
        if is_private {
            return Err(CoreError::PrivateWindowCannotStash(window_id));
        }

        let now = self.now_monotonic();
        let mut eligible: Vec<(usize, TabId)> = Vec::new();
        let mut skipped: Vec<(TabId, Vec<ProtectionReason>)> = Vec::new();

        for (idx, tab_id) in ordered_tabs.into_iter().enumerate() {
            let Some(tab) = self.tabs.get(&tab_id) else {
                continue;
            };
            if tab.is_pinned() {
                skipped.push((tab_id, vec![ProtectionReason::PinnedProtected]));
                continue;
            }
            if protect_splits && tab.split_pair_id.is_some() {
                skipped.push((tab_id, vec![ProtectionReason::KeepAwake]));
                continue;
            }
            let blockers = tab.hibernate_blockers(now, &self.config.memory);
            if !blockers.is_empty() {
                skipped.push((tab_id, blockers));
                continue;
            }
            eligible.push((idx, tab_id));
        }

        let folder_title = label.unwrap_or_else(|| format!("Stashed ({})", eligible.len()));
        let folder_id = self.create_folder(scope, None, folder_title, FolderKind::Stashed, true)?;

        let mut stashed_ids = Vec::new();
        let mut restore_entries = Vec::new();
        for (original_index, tab_id) in eligible {
            let Some(tab) = self.tabs.remove(&tab_id) else {
                continue;
            };
            if let Some(view_id) = tab.view_id {
                self.view_to_tab.remove(&view_id);
                if let Some(eng) = engine.as_deref_mut() {
                    let _ = eng.apply_lifecycle_op(
                        view_id,
                        TabLifecycleOp::Close {
                            mode: CloseMode::Cooperative,
                            expected_revision: tab.lifecycle.activity_revision,
                        },
                    );
                }
            }
            if let Some(win) = self.windows.get_mut(&window_id) {
                win.remove_tab_membership(tab_id);
            }
            let pin_id = self.add_pin(
                scope,
                Some(folder_id),
                tab.title.clone(),
                tab.current_url.clone(),
                tab.profile_id,
            )?;
            stashed_ids.push(tab_id);
            restore_entries.push(StashedTabRestore {
                tab_id,
                original_index,
                profile_id: tab.profile_id,
                opener_tab_id: tab.opener_tab_id,
                current_url: tab.current_url,
                title: tab.title,
                pin_id,
            });
        }

        inverse_ops.push(InverseOrgOp::UndoQuickStash {
            window_id,
            folder_id,
            entries: restore_entries,
        });
        Ok(ExecutedStash {
            folder_id,
            stashed_tabs: stashed_ids,
            skipped_protected: skipped,
        })
    }

    fn apply_inverse_ops(&mut self, inverse_ops: Vec<InverseOrgOp>) -> Result<(), CoreError> {
        for inv in inverse_ops.into_iter().rev() {
            match inv {
                InverseOrgOp::RemoveCreatedFolder { folder_id } => {
                    if self.folders.contains_key(&folder_id) {
                        self.delete_folder(folder_id)?;
                    }
                }
                InverseOrgOp::RestoreFolderTitle {
                    folder_id,
                    old_title,
                } => {
                    if let Some(f) = self.folders.get_mut(&folder_id) {
                        f.title = old_title;
                    }
                }
                InverseOrgOp::RestoreFolderParent {
                    folder_id,
                    old_parent,
                    old_index,
                } => {
                    if self.folders.contains_key(&folder_id) {
                        self.move_folder(folder_id, old_parent)?;
                        if let Some(f) = self.folders.get(&folder_id) {
                            let scope = f.scope;
                            self.reposition_folder_in_parent(
                                folder_id, scope, old_parent, old_index,
                            );
                        }
                    }
                }
                InverseOrgOp::RestoreFolderOrder {
                    folder_id,
                    scope,
                    parent,
                    old_index,
                } => {
                    if self.folders.contains_key(&folder_id) {
                        self.reposition_folder_in_parent(folder_id, scope, parent, old_index);
                    }
                }
                InverseOrgOp::RestoreFolderCollapsed {
                    folder_id,
                    old_collapsed,
                } => {
                    if let Some(f) = self.folders.get_mut(&folder_id) {
                        f.collapsed = old_collapsed;
                    }
                }
                InverseOrgOp::RestoreDeletedFolder { folders, pins } => {
                    for (folder, idx) in folders {
                        let id = folder.id;
                        let scope = folder.scope;
                        let parent = folder.parent_folder_id;
                        self.folders.insert(id, folder);
                        if let Some(pid) = parent {
                            if let Some(p) = self.folders.get_mut(&pid)
                                && !p.child_folders.contains(&id)
                            {
                                let clamped = idx.min(p.child_folders.len());
                                p.child_folders.insert(clamped, id);
                            }
                        } else {
                            let list = self.top_level_folders.entry(scope).or_default();
                            if !list.contains(&id) {
                                let clamped = idx.min(list.len());
                                list.insert(clamped, id);
                            }
                        }
                    }
                    for (pin, idx) in pins {
                        self.restore_pin_at(pin, idx);
                    }
                }
                InverseOrgOp::RestoreTabFolder {
                    tab_id,
                    old_folder,
                    old_folder_index,
                    old_pin,
                    created_pin_id,
                } => {
                    if !self.tabs.contains_key(&tab_id) {
                        continue;
                    }
                    if let Some(cur_fid) = self.tabs.get(&tab_id).and_then(|t| t.folder_id) {
                        if let Some(f) = self.folders.get_mut(&cur_fid) {
                            f.tabs.retain(|&id| id != tab_id);
                        }
                        if let Some(tab) = self.tabs.get_mut(&tab_id) {
                            tab.folder_id = None;
                        }
                    }
                    if let Some(new_pid) = created_pin_id
                        && self.pins.contains_key(&new_pid)
                    {
                        let _ = self.unpin(new_pid)?;
                    }
                    if let Some((mut pin, old_idx)) = old_pin {
                        let pid = pin.id;
                        if self.pins.contains_key(&pid) {
                            let scope = pin.scope;
                            let target_folder = pin.folder_id;
                            let _ = self.move_pin(pid, target_folder);
                            self.reposition_pin_in_container(pid, scope, target_folder, old_idx);
                        } else {
                            pin.tab_id = Some(tab_id);
                            self.restore_pin_at(pin, old_idx);
                            if let Some(tab) = self.tabs.get_mut(&tab_id) {
                                tab.pin_id = Some(pid);
                            }
                        }
                    }
                    if let Some(prev_fid) = old_folder
                        && let Some(folder) = self.folders.get_mut(&prev_fid)
                    {
                        folder.tabs.retain(|&id| id != tab_id);
                        let pos = old_folder_index
                            .unwrap_or(folder.tabs.len())
                            .min(folder.tabs.len());
                        folder.tabs.insert(pos, tab_id);
                        if let Some(tab) = self.tabs.get_mut(&tab_id) {
                            tab.folder_id = Some(prev_fid);
                        }
                    }
                }
                InverseOrgOp::RemoveCreatedPin { pin_id } => {
                    if self.pins.contains_key(&pin_id) {
                        let _ = self.unpin(pin_id)?;
                    }
                }
                InverseOrgOp::RestoreRemovedPin { pin, old_index } => {
                    self.restore_pin_at(pin, old_index);
                }
                InverseOrgOp::RestorePinFolder {
                    pin_id,
                    old_folder,
                    old_index,
                } => {
                    if let Some(scope) = self.pins.get(&pin_id).map(|p| p.scope) {
                        self.move_pin(pin_id, old_folder)?;
                        self.reposition_pin_in_container(pin_id, scope, old_folder, old_index);
                    }
                }
                InverseOrgOp::UndoPinTab { pin_id, tab_id } => {
                    if self.pins.contains_key(&pin_id) {
                        let _ = self.unpin(pin_id)?;
                    }
                    if let Some(tab) = self.tabs.get_mut(&tab_id) {
                        tab.pin_id = None;
                    }
                }
                InverseOrgOp::UndoUnpinTab {
                    mut pin,
                    old_index,
                    tab_id,
                } => {
                    pin.tab_id = tab_id.filter(|tid| self.tabs.contains_key(tid));
                    let pid = pin.id;
                    self.restore_pin_at(pin, old_index);
                    if let Some(tid) = tab_id
                        && let Some(tab) = self.tabs.get_mut(&tid)
                    {
                        tab.pin_id = Some(pid);
                    }
                }
                InverseOrgOp::RestoreTabOrder {
                    window_id,
                    tab_id,
                    old_index,
                } => {
                    if self.windows.contains_key(&window_id) {
                        let _ = self.reorder_tab(window_id, tab_id, old_index);
                    }
                }
                InverseOrgOp::UndoQuickStash {
                    window_id,
                    folder_id,
                    mut entries,
                } => {
                    if self.folders.contains_key(&folder_id) {
                        let _ = self.delete_folder(folder_id);
                    }
                    entries.sort_by_key(|e| e.original_index);
                    let now = self.now_monotonic();
                    for entry in entries {
                        let _ = self.pins.remove(&entry.pin_id);
                        if !self.windows.contains_key(&window_id) {
                            continue;
                        }
                        self.tabs.insert(
                            entry.tab_id,
                            Tab {
                                id: entry.tab_id,
                                window_id,
                                profile_id: entry.profile_id,
                                opener_tab_id: entry.opener_tab_id,
                                pin_id: None,
                                global_pin_id: None,
                                split_pair_id: None,
                                folder_id: None,
                                view_id: None,
                                current_document_id: None,
                                current_url: entry.current_url,
                                title: entry.title,
                                is_loading: false,
                                has_post_data: false,
                                can_go_back: false,
                                can_go_forward: false,
                                crashed: false,
                                is_private: false,
                                lifecycle: TabLifecycleState::new(TabLifecycleTier::T5Cold, now),
                            },
                        );
                        if let Some(win) = self.windows.get_mut(&window_id) {
                            let idx = entry.original_index.min(win.tabs.len());
                            win.tabs.insert(idx, entry.tab_id);
                            win.mru_tabs.push(entry.tab_id);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn folder_index_in_parent(
        &self,
        folder_id: FolderId,
        scope: OrgScope,
        parent: Option<FolderId>,
    ) -> usize {
        if let Some(pid) = parent {
            self.folders
                .get(&pid)
                .and_then(|p| p.child_folders.iter().position(|&id| id == folder_id))
                .unwrap_or(0)
        } else {
            self.top_level_folders
                .get(&scope)
                .and_then(|v| v.iter().position(|&id| id == folder_id))
                .unwrap_or(0)
        }
    }

    fn reposition_folder_in_parent(
        &mut self,
        folder_id: FolderId,
        scope: OrgScope,
        parent: Option<FolderId>,
        target_idx: usize,
    ) {
        let list = if let Some(pid) = parent {
            self.folders.get_mut(&pid).map(|p| &mut p.child_folders)
        } else {
            self.top_level_folders.get_mut(&scope)
        };
        if let Some(list) = list
            && let Some(pos) = list.iter().position(|&id| id == folder_id)
        {
            let id = list.remove(pos);
            let idx = target_idx.min(list.len());
            list.insert(idx, id);
        }
    }

    fn pin_index_in_container(
        &self,
        pin_id: PinId,
        scope: OrgScope,
        folder_id: Option<FolderId>,
    ) -> usize {
        if let Some(fid) = folder_id {
            self.folders
                .get(&fid)
                .and_then(|f| f.pins.iter().position(|&id| id == pin_id))
                .unwrap_or(0)
        } else {
            self.top_level_pins
                .get(&scope)
                .and_then(|v| v.iter().position(|&id| id == pin_id))
                .unwrap_or(0)
        }
    }

    fn reposition_pin_in_container(
        &mut self,
        pin_id: PinId,
        scope: OrgScope,
        folder_id: Option<FolderId>,
        target_idx: usize,
    ) {
        let list = if let Some(fid) = folder_id {
            self.folders.get_mut(&fid).map(|f| &mut f.pins)
        } else {
            self.top_level_pins.get_mut(&scope)
        };
        if let Some(list) = list
            && let Some(pos) = list.iter().position(|&id| id == pin_id)
        {
            let id = list.remove(pos);
            let idx = target_idx.min(list.len());
            list.insert(idx, id);
        }
    }

    fn restore_pin_at(&mut self, pin: Pin, target_idx: usize) {
        let id = pin.id;
        let scope = pin.scope;
        let folder_id = pin.folder_id;
        let linked_tab = pin.tab_id;
        self.pins.insert(id, pin);
        if let Some(fid) = folder_id {
            if let Some(f) = self.folders.get_mut(&fid)
                && !f.pins.contains(&id)
            {
                let idx = target_idx.min(f.pins.len());
                f.pins.insert(idx, id);
            }
        } else {
            let list = self.top_level_pins.entry(scope).or_default();
            if !list.contains(&id) {
                let idx = target_idx.min(list.len());
                list.insert(idx, id);
            }
        }
        if let Some(tid) = linked_tab
            && let Some(tab) = self.tabs.get_mut(&tid)
        {
            tab.pin_id = Some(id);
        }
    }

    fn snapshot_folder_tree(
        &self,
        folder_id: FolderId,
        folders: &mut Vec<(Folder, usize)>,
        pins: &mut Vec<(Pin, usize)>,
    ) -> Result<(), CoreError> {
        let folder = self
            .folders
            .get(&folder_id)
            .ok_or(CoreError::UnknownFolder(folder_id))?;
        let idx = self.folder_index_in_parent(folder_id, folder.scope, folder.parent_folder_id);
        folders.push((folder.clone(), idx));
        for (pidx, &pid) in folder.pins.iter().enumerate() {
            if let Some(pin) = self.pins.get(&pid) {
                pins.push((pin.clone(), pidx));
            }
        }
        for &cid in &folder.child_folders {
            self.snapshot_folder_tree(cid, folders, pins)?;
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Bounded 2-Pane Splits (`ContentSlot`) & Cross-Window Detach/Re-attach
    // -------------------------------------------------------------------------

    #[must_use]
    pub fn split_pair(&self, pair_id: SplitPairId) -> Option<&SplitPair> {
        self.split_pairs.get(&pair_id)
    }

    /// Pair `primary` and `secondary` into a bounded 2-pane split inside `window_id`.
    ///
    /// Ratio is clamped strictly to `0.25..=0.75`. Focused pane becomes `T0`
    /// and its sibling becomes `T1: VisibleUnfocused`.
    pub fn split_tabs(
        &mut self,
        window_id: WindowId,
        primary: TabId,
        secondary: TabId,
        options: SplitOptions,
        engine: &mut dyn Engine,
    ) -> Result<SplitPairId, CoreError> {
        let pair_id = self.restore_split_pair(window_id, primary, secondary, options)?;
        let target_focus = match options.focused {
            SplitPane::Primary => primary,
            SplitPane::Secondary => secondary,
        };
        self.activate_tab(target_focus, engine)?;
        Ok(pair_id)
    }

    /// Rebuild a saved pair without loading its documents. Only the active
    /// slot of the session is presented after all pairs have been registered.
    pub fn restore_split_pair(
        &mut self,
        window_id: WindowId,
        primary: TabId,
        secondary: TabId,
        options: SplitOptions,
    ) -> Result<SplitPairId, CoreError> {
        if primary == secondary {
            return Err(CoreError::CannotSplitSameTab(primary));
        }
        let win = self
            .windows
            .get(&window_id)
            .ok_or(CoreError::UnknownWindow(window_id))?;
        if !win.tabs.contains(&primary) {
            return Err(CoreError::TabNotInWindow {
                tab_id: primary,
                window_id,
            });
        }
        if !win.tabs.contains(&secondary) {
            return Err(CoreError::TabNotInWindow {
                tab_id: secondary,
                window_id,
            });
        }
        let p_tab = self
            .tabs
            .get(&primary)
            .ok_or(CoreError::UnknownTab(primary))?;
        if p_tab.split_pair_id.is_some() {
            return Err(CoreError::AlreadyInSplit(primary));
        }
        let s_tab = self
            .tabs
            .get(&secondary)
            .ok_or(CoreError::UnknownTab(secondary))?;
        if s_tab.split_pair_id.is_some() {
            return Err(CoreError::AlreadyInSplit(secondary));
        }

        let pair_id = self.next_split_pair_id();
        let clamped_ratio = clamp_split_ratio(options.ratio);
        self.split_pairs.insert(
            pair_id,
            SplitPair {
                pair_id,
                window_id,
                axis: options.axis,
                ratio: clamped_ratio,
                primary,
                secondary,
                last_focused: options.focused,
                pinned: false,
            },
        );
        if let Some(t) = self.tabs.get_mut(&primary) {
            t.split_pair_id = Some(pair_id);
        }
        if let Some(t) = self.tabs.get_mut(&secondary) {
            t.split_pair_id = Some(pair_id);
        }

        Ok(pair_id)
    }

    /// Update the split ratio on `window_id`, clamped strictly to `0.25..=0.75`.
    pub fn set_split_ratio(&mut self, window_id: WindowId, ratio: f32) -> Result<f32, CoreError> {
        let clamped = clamp_split_ratio(ratio);
        let win = self
            .windows
            .get_mut(&window_id)
            .ok_or(CoreError::UnknownWindow(window_id))?;
        let Some(ContentSlot::Split {
            pair_id,
            ratio: slot_ratio,
            ..
        }) = &mut win.slot
        else {
            return Err(CoreError::WindowNotSplit(window_id));
        };
        *slot_ratio = clamped;
        let pid = *pair_id;
        if let Some(pair) = self.split_pairs.get_mut(&pid) {
            pair.ratio = clamped;
        }
        Ok(clamped)
    }

    /// Double-click divider reset to balanced `0.5 / 0.5`.
    pub fn reset_split_ratio(&mut self, window_id: WindowId) -> Result<f32, CoreError> {
        self.set_split_ratio(window_id, DEFAULT_SPLIT_RATIO)
    }

    /// Swap primary and secondary panes while keeping focus on the same tab.
    pub fn swap_split_panes(&mut self, window_id: WindowId) -> Result<(), CoreError> {
        let win = self
            .windows
            .get_mut(&window_id)
            .ok_or(CoreError::UnknownWindow(window_id))?;
        let Some(ContentSlot::Split {
            pair_id,
            primary,
            secondary,
            focused,
            ..
        }) = &mut win.slot
        else {
            return Err(CoreError::WindowNotSplit(window_id));
        };
        std::mem::swap(primary, secondary);
        *focused = focused.other();
        let pid = *pair_id;
        let new_primary = *primary;
        let new_secondary = *secondary;
        let new_focused = *focused;
        if let Some(pair) = self.split_pairs.get_mut(&pid) {
            pair.primary = new_primary;
            pair.secondary = new_secondary;
            pair.last_focused = new_focused;
        }
        Ok(())
    }

    /// Flip split axis between `Horizontal` (side-by-side) and `Vertical` (stacked).
    pub fn flip_split_axis(&mut self, window_id: WindowId) -> Result<SplitAxis, CoreError> {
        let win = self
            .windows
            .get_mut(&window_id)
            .ok_or(CoreError::UnknownWindow(window_id))?;
        let Some(ContentSlot::Split { pair_id, axis, .. }) = &mut win.slot else {
            return Err(CoreError::WindowNotSplit(window_id));
        };
        *axis = axis.flipped();
        let new_axis = *axis;
        let pid = *pair_id;
        if let Some(pair) = self.split_pairs.get_mut(&pid) {
            pair.axis = new_axis;
        }
        Ok(new_axis)
    }

    /// Move focus between `Primary` and `Secondary` split panes (`Ctrl+Alt+←/→`).
    pub fn focus_split_pane(
        &mut self,
        window_id: WindowId,
        pane: SplitPane,
        engine: &mut dyn Engine,
    ) -> Result<TabId, CoreError> {
        let (pair_id, new_focus_tab, old_focus_tab) = {
            let win = self
                .windows
                .get_mut(&window_id)
                .ok_or(CoreError::UnknownWindow(window_id))?;
            let Some(ContentSlot::Split {
                pair_id,
                primary,
                secondary,
                focused,
                ..
            }) = &mut win.slot
            else {
                return Err(CoreError::WindowNotSplit(window_id));
            };
            let pid = *pair_id;
            let prev = match *focused {
                SplitPane::Primary => *primary,
                SplitPane::Secondary => *secondary,
            };
            *focused = pane;
            let next = match pane {
                SplitPane::Primary => *primary,
                SplitPane::Secondary => *secondary,
            };
            win.record_mru(next);
            (pid, next, prev)
        };
        if let Some(pair) = self.split_pairs.get_mut(&pair_id) {
            pair.last_focused = pane;
        }
        if old_focus_tab != new_focus_tab {
            self.set_tab_visible_unfocused(old_focus_tab, engine)?;
            if self.focused_window_id == Some(window_id) {
                self.present_tab_as_focused(new_focus_tab, engine)?;
            }
        }
        Ok(new_focus_tab)
    }

    /// Unsplit `window_id` back into two ordinary adjacent tabs (`Ctrl+Alt+U`).
    ///
    /// Keeps the focused pane active (`Single(focused)`) and transitions the
    /// former sibling to `T2: Hidden`.
    pub fn unsplit(
        &mut self,
        window_id: WindowId,
        engine: &mut dyn Engine,
    ) -> Result<TabId, CoreError> {
        let (pair_id, focused_tab, sibling_tab) = {
            let win = self
                .windows
                .get_mut(&window_id)
                .ok_or(CoreError::UnknownWindow(window_id))?;
            let Some(slot @ ContentSlot::Split { pair_id, .. }) = win.slot else {
                return Err(CoreError::WindowNotSplit(window_id));
            };
            let focused = slot.focused_tab();
            let sibling = slot.unfocused_tab().expect("split has two panes");
            win.slot = Some(ContentSlot::Single(focused));
            (pair_id, focused, sibling)
        };
        self.split_pairs.remove(&pair_id);
        if let Some(t) = self.tabs.get_mut(&focused_tab) {
            t.split_pair_id = None;
        }
        if let Some(t) = self.tabs.get_mut(&sibling_tab) {
            t.split_pair_id = None;
        }
        self.hide_tab(sibling_tab, engine)?;
        Ok(focused_tab)
    }

    /// Mark or unmark a split pair as pinned.
    pub fn set_split_pinned(
        &mut self,
        pair_id: SplitPairId,
        pinned: bool,
    ) -> Result<(), CoreError> {
        let pair = self
            .split_pairs
            .get_mut(&pair_id)
            .ok_or(CoreError::UnknownSplitPair(pair_id))?;
        pair.pinned = pinned;
        Ok(())
    }

    /// Detach `tab_id` into a new real desktop window with **zero reload** and
    /// strict single-live-owner transfer (`Ctrl+Shift+O`, `docs/windows.md` §2).
    ///
    /// Detached windows default to an auto-folded vertical rail (`config.detached_fold_rail`).
    pub fn detach_tab(
        &mut self,
        tab_id: TabId,
        fold_rail: Option<bool>,
        engine: &mut dyn Engine,
    ) -> Result<WindowId, CoreError> {
        let (src_win_id, is_private, src_workspace, src_priv_profile) = {
            let tab = self
                .tabs
                .get(&tab_id)
                .ok_or(CoreError::UnknownTab(tab_id))?;
            let src_win = self
                .windows
                .get(&tab.window_id)
                .ok_or(CoreError::UnknownWindow(tab.window_id))?;
            (
                src_win.id,
                src_win.is_private(),
                src_win.workspace_id,
                src_win.private_profile_id,
            )
        };

        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.detach_in_progress = true;
        }

        // Remove `tab_id` from source window (collapsing any split cleanly).
        self.remove_tab_from_window_for_transfer(src_win_id, tab_id, engine)?;

        // Demote previously focused window's active tab to T1 since the new
        // detached window becomes focused.
        if let Some(prev_focus_win) = self.focused_window_id
            && let Some(prev_tab) = self
                .windows
                .get(&prev_focus_win)
                .and_then(Window::focused_tab)
        {
            self.set_tab_visible_unfocused(prev_tab, engine)?;
        }

        let new_win_id = self.next_window_id();
        let kind = if is_private {
            WindowKind::Private
        } else {
            WindowKind::Detached {
                source_window: Some(src_win_id),
            }
        };
        let rail_folded = fold_rail.unwrap_or(self.config.detached_fold_rail);
        self.windows.insert(
            new_win_id,
            Window {
                id: new_win_id,
                kind,
                workspace_id: src_workspace,
                private_profile_id: src_priv_profile,
                rail_folded,
                tabs: vec![tab_id],
                mru_tabs: vec![tab_id],
                mru_cycle: None,
                slot: Some(ContentSlot::Single(tab_id)),
            },
        );
        self.window_order.push(new_win_id);
        self.focused_window_id = Some(new_win_id);

        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.window_id = new_win_id;
            tab.lifecycle.detach_in_progress = false;
        }
        self.present_tab_as_focused(tab_id, engine)?;
        Ok(new_win_id)
    }

    /// Re-attach `tab_id` from its current window into `target_window_id` either
    /// as an ordinary tab or directly into a 2-pane split (`Ctrl+Shift+I`), with
    /// zero reload and strict single-live-owner transfer.
    ///
    /// Automatically closes the source window if it was a [`WindowKind::Detached`]
    /// window and now holds zero tabs.
    pub fn attach_tab(
        &mut self,
        tab_id: TabId,
        target_window_id: WindowId,
        mode: AttachMode,
        engine: &mut dyn Engine,
    ) -> Result<(), CoreError> {
        let (src_win_id, tab_is_private) = {
            let tab = self
                .tabs
                .get(&tab_id)
                .ok_or(CoreError::UnknownTab(tab_id))?;
            (tab.window_id, tab.is_private)
        };
        let (target_is_private, target_slot) = {
            let dst = self
                .windows
                .get(&target_window_id)
                .ok_or(CoreError::UnknownWindow(target_window_id))?;
            (dst.is_private(), dst.slot)
        };

        if tab_is_private != target_is_private {
            return Err(CoreError::PrivacyBoundaryViolation {
                tab_id,
                target_window_id,
            });
        }

        if src_win_id == target_window_id {
            return match mode {
                AttachMode::AsTab => self.activate_tab(tab_id, engine),
                AttachMode::AsSplit { axis, ratio } => {
                    let Some(ContentSlot::Single(existing)) = target_slot else {
                        return Err(CoreError::WindowAlreadySplit(target_window_id));
                    };
                    let _ = self.split_tabs(
                        target_window_id,
                        existing,
                        tab_id,
                        SplitOptions {
                            axis,
                            ratio,
                            focused: SplitPane::Secondary,
                        },
                        engine,
                    )?;
                    Ok(())
                }
            };
        }

        // Pre-validate `AsSplit` BEFORE mutating the source window!
        let split_anchor = match mode {
            AttachMode::AsTab => None,
            AttachMode::AsSplit { .. } => match target_slot {
                Some(ContentSlot::Single(existing)) => Some(existing),
                Some(ContentSlot::Split { .. }) => {
                    return Err(CoreError::WindowAlreadySplit(target_window_id));
                }
                None => None,
            },
        };

        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.detach_in_progress = true;
        }

        self.remove_tab_from_window_for_transfer(src_win_id, tab_id, engine)?;

        // Reassign single live owner to target window.
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.window_id = target_window_id;
            tab.lifecycle.detach_in_progress = false;
        }
        if let Some(dst) = self.windows.get_mut(&target_window_id) {
            dst.tabs.push(tab_id);
        }

        // Clean up empty detached source window (`docs/windows.md` §2).
        let close_empty_detached = self
            .windows
            .get(&src_win_id)
            .is_some_and(|w| matches!(w.kind, WindowKind::Detached { .. }) && w.tabs.is_empty());
        if close_empty_detached {
            self.windows.remove(&src_win_id);
            self.window_order.retain(|&id| id != src_win_id);
            if self.focused_window_id == Some(src_win_id) {
                self.focused_window_id = Some(target_window_id);
            }
        }

        match (mode, split_anchor) {
            (AttachMode::AsSplit { axis, ratio }, Some(existing)) => {
                let _ = self.split_tabs(
                    target_window_id,
                    existing,
                    tab_id,
                    SplitOptions {
                        axis,
                        ratio,
                        focused: SplitPane::Secondary,
                    },
                    engine,
                )?;
            }
            _ => {
                self.activate_tab(tab_id, engine)?;
            }
        }
        Ok(())
    }

    /// Pull an existing live tab from another window into `target_window_id`
    /// (`Shift+Enter` in cross-window `Ctrl+K`), preserving single-live-owner.
    pub fn pull_tab_to_window(
        &mut self,
        tab_id: TabId,
        target_window_id: WindowId,
        engine: &mut dyn Engine,
    ) -> Result<(), CoreError> {
        self.attach_tab(tab_id, target_window_id, AttachMode::AsTab, engine)
    }

    fn remove_tab_from_window_for_transfer(
        &mut self,
        src_win_id: WindowId,
        tab_id: TabId,
        engine: &mut dyn Engine,
    ) -> Result<(), CoreError> {
        let mut surviving_sibling = None;
        if let Some(pair_id) = self.tabs.get(&tab_id).and_then(|t| t.split_pair_id)
            && let Some(pair) = self.split_pairs.remove(&pair_id)
            && let Some(sib) = pair.sibling_of(tab_id)
        {
            surviving_sibling = Some(sib);
            if let Some(sib_tab) = self.tabs.get_mut(&sib) {
                sib_tab.split_pair_id = None;
            }
        }
        if let Some(fid) = self.tabs.get(&tab_id).and_then(|t| t.folder_id)
            && let Some(folder) = self.folders.get_mut(&fid)
        {
            folder.tabs.retain(|&id| id != tab_id);
        }
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.split_pair_id = None;
            tab.folder_id = None;
        }

        let was_visible = self
            .windows
            .get(&src_win_id)
            .and_then(|w| w.slot.as_ref())
            .is_some_and(|s| s.contains(tab_id));
        if let Some(src_win) = self.windows.get_mut(&src_win_id) {
            src_win.remove_tab_membership(tab_id);
            if was_visible {
                src_win.slot = None;
            }
        }

        if was_visible {
            let replacement = surviving_sibling.or_else(|| {
                self.windows.get(&src_win_id).and_then(|w| {
                    w.mru_tabs
                        .first()
                        .copied()
                        .or_else(|| w.tabs.first().copied())
                })
            });
            if let Some(rep_id) = replacement {
                self.activate_tab_in_window(src_win_id, rep_id, engine)?;
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Protection Mutators & Tiered RAM Lifecycle (`T0`–`T5`)
    // -------------------------------------------------------------------------

    pub fn tab_protection_reasons(
        &self,
        tab_id: TabId,
    ) -> Result<Vec<ProtectionReason>, CoreError> {
        let tab = self
            .tabs
            .get(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?;
        Ok(tab.protection_reasons(self.now_monotonic(), &self.config.memory))
    }

    pub fn set_tab_active_draft(
        &mut self,
        tab_id: TabId,
        active: bool,
        engine: Option<&mut dyn Engine>,
    ) -> Result<(), CoreError> {
        let view_id = self
            .tabs
            .get(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?
            .view_id;
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.active_draft = active;
        }
        if active {
            self.bump_tab_revision_if_live(tab_id, view_id, engine)?;
        }
        Ok(())
    }

    pub fn set_tab_audible(
        &mut self,
        tab_id: TabId,
        audible: bool,
        engine: Option<&mut dyn Engine>,
    ) -> Result<(), CoreError> {
        let now = self.now_monotonic();
        let view_id = self
            .tabs
            .get(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?
            .view_id;
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            if tab.lifecycle.audible || audible {
                tab.lifecycle.last_media_active_at = Some(now);
            }
            tab.lifecycle.audible = audible;
        }
        if audible {
            self.bump_tab_revision_if_live(tab_id, view_id, engine)?;
        }
        Ok(())
    }

    pub fn set_tab_webrtc(
        &mut self,
        tab_id: TabId,
        active: bool,
        engine: Option<&mut dyn Engine>,
    ) -> Result<(), CoreError> {
        let view_id = self
            .tabs
            .get(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?
            .view_id;
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.webrtc = active;
        }
        if active {
            self.bump_tab_revision_if_live(tab_id, view_id, engine)?;
        }
        Ok(())
    }

    pub fn set_tab_download_active(
        &mut self,
        tab_id: TabId,
        download_id: u64,
        active: bool,
        engine: Option<&mut dyn Engine>,
    ) -> Result<(), CoreError> {
        let view_id = self
            .tabs
            .get(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?
            .view_id;
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            if active {
                tab.lifecycle.active_downloads.insert(download_id);
            } else {
                tab.lifecycle.active_downloads.remove(&download_id);
            }
        }
        if active {
            self.bump_tab_revision_if_live(tab_id, view_id, engine)?;
        }
        Ok(())
    }

    pub fn set_tab_pip(
        &mut self,
        tab_id: TabId,
        active: bool,
        engine: Option<&mut dyn Engine>,
    ) -> Result<(), CoreError> {
        let view_id = self
            .tabs
            .get(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?
            .view_id;
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.pip = active;
        }
        if active {
            self.bump_tab_revision_if_live(tab_id, view_id, engine)?;
        }
        Ok(())
    }

    pub fn add_tab_loan(
        &mut self,
        tab_id: TabId,
        loan_id: impl Into<String>,
        engine: Option<&mut dyn Engine>,
    ) -> Result<(), CoreError> {
        let view_id = self
            .tabs
            .get(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?
            .view_id;
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.active_loans.insert(loan_id.into());
        }
        self.bump_tab_revision_if_live(tab_id, view_id, engine)
    }

    pub fn remove_tab_loan(&mut self, tab_id: TabId, loan_id: &str) -> Result<(), CoreError> {
        let tab = self
            .tabs
            .get_mut(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?;
        tab.lifecycle.active_loans.remove(loan_id);
        Ok(())
    }

    pub fn add_tab_grant(
        &mut self,
        tab_id: TabId,
        grant_id: impl Into<String>,
        engine: Option<&mut dyn Engine>,
    ) -> Result<(), CoreError> {
        let view_id = self
            .tabs
            .get(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?
            .view_id;
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.active_grants.insert(grant_id.into());
        }
        self.bump_tab_revision_if_live(tab_id, view_id, engine)
    }

    pub fn remove_tab_grant(&mut self, tab_id: TabId, grant_id: &str) -> Result<(), CoreError> {
        let tab = self
            .tabs
            .get_mut(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?;
        tab.lifecycle.active_grants.remove(grant_id);
        Ok(())
    }

    pub fn set_tab_keep_awake(
        &mut self,
        tab_id: TabId,
        keep_awake: bool,
        engine: Option<&mut dyn Engine>,
    ) -> Result<(), CoreError> {
        let view_id = self
            .tabs
            .get(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?
            .view_id;
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.keep_awake = keep_awake;
        }
        if keep_awake {
            self.bump_tab_revision_if_live(tab_id, view_id, engine)?;
        }
        Ok(())
    }

    fn bump_tab_revision_if_live(
        &mut self,
        tab_id: TabId,
        view_id: Option<ViewId>,
        engine: Option<&mut dyn Engine>,
    ) -> Result<(), CoreError> {
        if let (Some(vid), Some(eng)) = (view_id, engine) {
            let rev = eng.bump_activity_revision(vid)?;
            if let Some(tab) = self.tabs.get_mut(&tab_id) {
                tab.lifecycle.activity_revision = rev;
            }
        } else if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.activity_revision += 1;
        }
        Ok(())
    }

    /// Evaluate the tiered `T0`–`T5` RAM lifecycle policy against the current
    /// monotonic [`Clock`] reading (`docs/memory.md` §2).
    ///
    /// - Ranks hidden tabs by LRU (oldest `last_focused_at` first).
    /// - Freezes eligible `T2: Hidden` tabs after `policy.freeze_after`.
    /// - Automatic hibernation (`T2`/`T3 -> T4`) runs ONLY when
    ///   `policy.auto_hibernate_enabled == true` (strictly `false` by default)
    ///   and never overrides any active [`ProtectionReason`].
    pub fn tick_lifecycle(
        &mut self,
        engine: &mut dyn Engine,
    ) -> Result<LifecycleTickReport, CoreError> {
        let now = self.now_monotonic();
        let policy = self.config.memory.clone();
        let mut report = LifecycleTickReport::default();

        // Collect all live hidden tabs sorted by LRU (oldest last_focused_at first).
        let mut hidden_candidates: Vec<(Duration, TabId)> = self
            .tabs
            .values()
            .filter(|t| {
                t.view_id.is_some()
                    && matches!(
                        t.lifecycle.observed,
                        TabLifecycleTier::T2Hidden | TabLifecycleTier::T3Frozen
                    )
                    && t.lifecycle.pending.is_none()
            })
            .map(|t| (t.lifecycle.last_focused_at, t.id))
            .collect();
        hidden_candidates.sort_by_key(|&(focused_at, id)| (focused_at, id));

        let mut live_human_count = self
            .tabs
            .values()
            .filter(|t| !t.is_private && t.view_id.is_some())
            .count();

        // Pass 1: Evaluate `T2 -> T3` freezing after `freeze_after`.
        if let Some(freeze_after) = policy.freeze_after {
            for &(_, tab_id) in &hidden_candidates {
                let Some(tab) = self.tabs.get(&tab_id) else {
                    continue;
                };
                if tab.lifecycle.observed != TabLifecycleTier::T2Hidden
                    || tab.lifecycle.pending.is_some()
                {
                    continue;
                }
                let hidden_elapsed = tab
                    .lifecycle
                    .hidden_since
                    .map(|since| now.saturating_sub(since))
                    .unwrap_or(Duration::ZERO);
                if hidden_elapsed < freeze_after {
                    continue;
                }
                let blockers = tab.freeze_blockers(now, &policy);
                if !blockers.is_empty() {
                    report.skipped_protected.push((tab_id, blockers));
                    continue;
                }
                let Some(view_id) = tab.view_id else {
                    continue;
                };
                let rev = tab.lifecycle.activity_revision;
                match engine.apply_lifecycle_op(
                    view_id,
                    TabLifecycleOp::SetWebLifecycleState {
                        state: WebLifecycleState::Frozen,
                        expected_revision: rev,
                    },
                ) {
                    Ok(()) => {
                        if let Some(t) = self.tabs.get_mut(&tab_id) {
                            t.lifecycle.desired = TabLifecycleTier::T3Frozen;
                            t.lifecycle.pending =
                                Some(PendingLifecycleOp::Freezing { revision: rev });
                        }
                        report.freeze_requested.push(tab_id);
                    }
                    Err(EngineError::StaleActivityRevision {
                        current_revision, ..
                    }) => {
                        if let Some(t) = self.tabs.get_mut(&tab_id) {
                            t.lifecycle.activity_revision = current_revision;
                        }
                    }
                    Err(e) => return Err(CoreError::Engine(e)),
                }
            }
        }

        // Pass 2: Automatic hibernation ONLY when explicitly enabled.
        if policy.auto_hibernate_enabled {
            for &(_, tab_id) in &hidden_candidates {
                let Some(tab) = self.tabs.get(&tab_id) else {
                    continue;
                };
                if tab.lifecycle.pending.is_some() || tab.view_id.is_none() {
                    continue;
                }
                let hidden_elapsed = tab
                    .lifecycle
                    .hidden_since
                    .map(|since| now.saturating_sub(since))
                    .unwrap_or(Duration::ZERO);
                let time_eligible = policy
                    .hibernate_after
                    .is_some_and(|after| hidden_elapsed >= after);
                let cap_eligible = !tab.is_private && live_human_count > policy.max_live_tabs;
                if !time_eligible && !cap_eligible {
                    continue;
                }

                let blockers = tab.hibernate_blockers(now, &policy);
                if !blockers.is_empty() {
                    if !report.skipped_protected.iter().any(|(id, _)| *id == tab_id) {
                        report.skipped_protected.push((tab_id, blockers));
                    }
                    continue;
                }

                let was_frozen = tab.lifecycle.observed == TabLifecycleTier::T3Frozen;
                self.dispatch_cooperative_hibernation(tab_id, engine)?;
                if was_frozen {
                    report.thawed_for_hibernation.push(tab_id);
                }
                report.hibernation_requested.push(tab_id);
                if !self.tabs[&tab_id].is_private {
                    live_human_count = live_human_count.saturating_sub(1);
                }
            }
        }

        Ok(report)
    }

    /// Manually request cooperative hibernation (`tab.hibernate`) for `tab_id`.
    ///
    /// Works even when automatic hibernation is `off`, while strictly enforcing
    /// every active [`ProtectionReason`] (no force flag bypasses protections).
    pub fn hibernate_tab(
        &mut self,
        tab_id: TabId,
        engine: &mut dyn Engine,
    ) -> Result<(), CoreError> {
        let now = self.now_monotonic();
        let tab = self
            .tabs
            .get(&tab_id)
            .ok_or(CoreError::UnknownTab(tab_id))?;
        if tab.view_id.is_none() {
            return Err(CoreError::TabNotLive(tab_id));
        }
        let blockers = tab.hibernate_blockers(now, &self.config.memory);
        if !blockers.is_empty() {
            return Err(CoreError::TabProtected {
                tab_id,
                reasons: blockers,
            });
        }
        self.dispatch_cooperative_hibernation(tab_id, engine)
    }

    fn dispatch_cooperative_hibernation(
        &mut self,
        tab_id: TabId,
        engine: &mut dyn Engine,
    ) -> Result<(), CoreError> {
        let now = self.now_monotonic();
        let (view_id, rev, was_frozen, record) = {
            let tab = self
                .tabs
                .get(&tab_id)
                .ok_or(CoreError::UnknownTab(tab_id))?;
            let view_id = tab.view_id.ok_or(CoreError::TabNotLive(tab_id))?;
            let record = HibernateRecord {
                url: tab.current_url.clone(),
                title: tab.title.clone(),
                profile_id: tab.profile_id,
                zoom: tab.lifecycle.zoom,
                scroll_y: tab.lifecycle.scroll_y,
                hibernated_at: now,
            };
            (
                view_id,
                tab.lifecycle.activity_revision,
                tab.lifecycle.observed == TabLifecycleTier::T3Frozen,
                record,
            )
        };

        // Per docs/memory.md §2.4: if frozen, thaw while hidden first before
        // cooperative CloseBrowser(false).
        if was_frozen {
            engine.apply_lifecycle_op(
                view_id,
                TabLifecycleOp::SetWebLifecycleState {
                    state: WebLifecycleState::Active,
                    expected_revision: rev,
                },
            )?;
            if let Some(tab) = self.tabs.get_mut(&tab_id) {
                tab.lifecycle.observed = TabLifecycleTier::T2Hidden;
            }
        }

        engine.apply_lifecycle_op(
            view_id,
            TabLifecycleOp::Close {
                mode: CloseMode::Cooperative,
                expected_revision: rev,
            },
        )?;

        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.desired = TabLifecycleTier::T4Hibernated;
            tab.lifecycle.pending = Some(PendingLifecycleOp::ClosingForHibernation {
                revision: rev,
                pending_record: record,
            });
        }
        Ok(())
    }

    /// Wake a `T4: Hibernated` or `T5: Cold` tab (or thaw a `T3: Frozen` tab)
    /// and return its live [`ViewId`].
    pub fn wake_tab(
        &mut self,
        tab_id: TabId,
        engine: &mut dyn Engine,
    ) -> Result<ViewId, CoreError> {
        let (existing_view, profile_id, url, observed, rev) = {
            let tab = self
                .tabs
                .get(&tab_id)
                .ok_or(CoreError::UnknownTab(tab_id))?;
            (
                tab.view_id,
                tab.profile_id,
                tab.current_url.clone(),
                tab.lifecycle.observed,
                tab.lifecycle.activity_revision,
            )
        };

        if let Some(view_id) = existing_view {
            if observed == TabLifecycleTier::T3Frozen {
                engine.apply_lifecycle_op(
                    view_id,
                    TabLifecycleOp::SetWebLifecycleState {
                        state: WebLifecycleState::Active,
                        expected_revision: rev,
                    },
                )?;
                if let Some(tab) = self.tabs.get_mut(&tab_id) {
                    tab.lifecycle.observed = TabLifecycleTier::T2Hidden;
                    tab.lifecycle.pending = None;
                }
            }
            return Ok(view_id);
        }

        let context_id = self.ensure_context_for_profile(profile_id, engine)?;
        let initially_hidden = !self
            .tabs
            .get(&tab_id)
            .is_some_and(|t| t.lifecycle.desired.is_visible());
        let view_id = engine.create_view(CreateViewSpec {
            context_id,
            initial_url: Some(url),
            geometry: ViewportGeometry::default(),
            initially_hidden,
        })?;
        self.view_to_tab.insert(view_id, tab_id);
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.view_id = Some(view_id);
            tab.current_document_id = None;
            tab.crashed = false;
            tab.lifecycle.activity_revision = 1;
            tab.lifecycle.pending = None;
            tab.lifecycle.observed = if initially_hidden {
                TabLifecycleTier::T2Hidden
            } else {
                tab.lifecycle.desired
            };
        }
        Ok(view_id)
    }

    /// Drain all queued [`EngineEvent`]s from `engine` and apply them to state.
    ///
    /// - Rejects stale document navigations (`commit.document_id <= current_document_id`)
    ///   and delayed events for closed/hibernated views.
    /// - Commits `T4: Hibernated` strictly upon `ViewClosed` (`OnBeforeClose`).
    /// - Aborts hibernation and marks `ActiveDraft` upon `BeforeUnloadCancelled`.
    /// - Dispatches compensating `Active` thaw if a late `Frozen` confirmation
    ///   arrives after the tab became visible or advanced its activity revision.
    pub fn process_engine_events(
        &mut self,
        engine: &mut dyn Engine,
    ) -> Result<EventProcessReport, CoreError> {
        let events = engine.drain_events();
        let mut report = EventProcessReport::default();

        for event in events {
            match event {
                EngineEvent::ViewCreated { .. } | EngineEvent::VisibilityChanged { .. } => {}
                EngineEvent::NavigationStarted { view_id, .. } => {
                    let Some(&tab_id) = self.view_to_tab.get(&view_id) else {
                        report.ignored_stale_events += 1;
                        continue;
                    };
                    if let Some(tab) = self.tabs.get_mut(&tab_id) {
                        tab.is_loading = true;
                    }
                }
                EngineEvent::NavigationCommitted(commit) => {
                    self.apply_navigation_commit(commit, &mut report);
                }
                EngineEvent::NavigationFailed { view_id, .. } => {
                    let Some(&tab_id) = self.view_to_tab.get(&view_id) else {
                        report.ignored_stale_events += 1;
                        continue;
                    };
                    if let Some(tab) = self.tabs.get_mut(&tab_id) {
                        tab.is_loading = false;
                    }
                }
                EngineEvent::TitleChanged {
                    view_id,
                    document_id,
                    title,
                } => {
                    let Some(&tab_id) = self.view_to_tab.get(&view_id) else {
                        report.ignored_stale_events += 1;
                        continue;
                    };
                    if let Some(tab) = self.tabs.get_mut(&tab_id) {
                        if tab.current_document_id != Some(document_id) {
                            report.ignored_stale_events += 1;
                            continue;
                        }
                        tab.title = title;
                    }
                }
                EngineEvent::LoadingStateChanged {
                    view_id,
                    document_id,
                    is_loading,
                } => {
                    let Some(&tab_id) = self.view_to_tab.get(&view_id) else {
                        report.ignored_stale_events += 1;
                        continue;
                    };
                    if let Some(tab) = self.tabs.get_mut(&tab_id) {
                        if let (Some(ev_doc), Some(cur_doc)) =
                            (document_id, tab.current_document_id)
                            && ev_doc < cur_doc
                        {
                            report.ignored_stale_events += 1;
                            continue;
                        }
                        tab.is_loading = is_loading;
                    }
                }
                EngineEvent::WebLifecycleStateChanged {
                    view_id,
                    state,
                    revision,
                    ..
                } => {
                    let Some(&tab_id) = self.view_to_tab.get(&view_id) else {
                        report.ignored_stale_events += 1;
                        continue;
                    };
                    match state {
                        WebLifecycleState::Frozen => {
                            let needs_compensating_thaw = self.tabs.get(&tab_id).is_some_and(|t| {
                                t.lifecycle.desired.is_visible()
                                    || t.lifecycle.observed.is_visible()
                                    || revision != t.lifecycle.activity_revision
                            });
                            if needs_compensating_thaw {
                                let cur_rev = self.tabs[&tab_id].lifecycle.activity_revision;
                                let _ = engine.apply_lifecycle_op(
                                    view_id,
                                    TabLifecycleOp::SetWebLifecycleState {
                                        state: WebLifecycleState::Active,
                                        expected_revision: cur_rev,
                                    },
                                );
                                if self.tabs[&tab_id].lifecycle.desired.is_visible() {
                                    let _ =
                                        engine.apply_lifecycle_op(view_id, TabLifecycleOp::Show);
                                }
                                report.compensating_thaws.push(tab_id);
                            } else if let Some(tab) = self.tabs.get_mut(&tab_id) {
                                tab.lifecycle.observed = TabLifecycleTier::T3Frozen;
                                if matches!(
                                    tab.lifecycle.pending,
                                    Some(PendingLifecycleOp::Freezing { .. })
                                ) {
                                    tab.lifecycle.pending = None;
                                }
                                report.frozen_tabs.push(tab_id);
                            }
                        }
                        WebLifecycleState::Active => {
                            if let Some(tab) = self.tabs.get_mut(&tab_id) {
                                if tab.lifecycle.observed == TabLifecycleTier::T3Frozen {
                                    tab.lifecycle.observed = TabLifecycleTier::T2Hidden;
                                }
                                if matches!(
                                    tab.lifecycle.pending,
                                    Some(PendingLifecycleOp::Thawing { .. })
                                ) {
                                    tab.lifecycle.pending = None;
                                }
                            }
                        }
                    }
                }
                EngineEvent::LifecycleOpRejectedStale {
                    view_id,
                    current_revision,
                    ..
                } => {
                    let Some(&tab_id) = self.view_to_tab.get(&view_id) else {
                        report.ignored_stale_events += 1;
                        continue;
                    };
                    if let Some(tab) = self.tabs.get_mut(&tab_id) {
                        tab.lifecycle.activity_revision = current_revision;
                        tab.lifecycle.pending = None;
                        tab.lifecycle.desired = tab.lifecycle.observed;
                    }
                }
                EngineEvent::BeforeUnloadRequested { .. } => {}
                EngineEvent::BeforeUnloadCancelled { view_id, .. } => {
                    let Some(&tab_id) = self.view_to_tab.get(&view_id) else {
                        report.ignored_stale_events += 1;
                        continue;
                    };
                    if let Some(tab) = self.tabs.get_mut(&tab_id) {
                        tab.lifecycle.pending = None;
                        tab.lifecycle.desired = tab.lifecycle.observed;
                        tab.lifecycle.before_unload_protected = true;
                        tab.lifecycle.active_draft = true;
                    }
                    report.aborted_hibernations.push(tab_id);
                }
                EngineEvent::ViewClosing { .. } => {}
                EngineEvent::ViewClosed { view_id } => {
                    let Some(tab_id) = self.view_to_tab.remove(&view_id) else {
                        report.ignored_stale_events += 1;
                        continue;
                    };
                    let mut should_reopen = false;
                    if let Some(tab) = self.tabs.get_mut(&tab_id) {
                        tab.view_id = None;
                        tab.current_document_id = None;
                        let pending = tab.lifecycle.pending.take();
                        if let Some(PendingLifecycleOp::ClosingForHibernation {
                            pending_record,
                            ..
                        }) = pending
                        {
                            if tab.lifecycle.desired.is_visible() {
                                // Focus returned while cooperative close was already irreversible:
                                // commit close first, then reopen cleanly without duplicate views.
                                tab.lifecycle.observed = TabLifecycleTier::T4Hibernated;
                                should_reopen = true;
                            } else {
                                tab.lifecycle.observed = TabLifecycleTier::T4Hibernated;
                                tab.lifecycle.desired = TabLifecycleTier::T4Hibernated;
                                tab.lifecycle.hibernate_record = Some(pending_record);
                                report.hibernated_tabs.push(tab_id);
                            }
                        } else {
                            tab.lifecycle.observed = TabLifecycleTier::T4Hibernated;
                        }
                    }
                    if should_reopen {
                        let _ = self.wake_tab(tab_id, engine)?;
                        if self.tabs[&tab_id].lifecycle.desired == TabLifecycleTier::T0Focused {
                            self.present_tab_as_focused(tab_id, engine)?;
                        } else {
                            self.present_tab_as_visible_unfocused(tab_id, engine)?;
                        }
                        report.reopened_after_close.push(tab_id);
                    }
                }
                EngineEvent::RendererExited { view_id, .. } => {
                    let Some(&tab_id) = self.view_to_tab.get(&view_id) else {
                        report.ignored_stale_events += 1;
                        continue;
                    };
                    if let Some(tab) = self.tabs.get_mut(&tab_id) {
                        tab.crashed = true;
                        tab.is_loading = false;
                        tab.current_document_id = None;
                        tab.lifecycle.pending = None;
                    }
                    report.crashed_tabs.push(tab_id);
                }
                EngineEvent::HostCrashed { affected_views, .. } => {
                    self.profile_contexts.clear();
                    for view_id in affected_views {
                        if let Some(tab_id) = self.view_to_tab.remove(&view_id) {
                            if let Some(tab) = self.tabs.get_mut(&tab_id) {
                                tab.view_id = None;
                                tab.current_document_id = None;
                                tab.crashed = true;
                                tab.is_loading = false;
                                tab.lifecycle.pending = None;
                                tab.lifecycle.observed = TabLifecycleTier::T5Cold;
                            }
                            report.crashed_tabs.push(tab_id);
                        }
                    }
                }
                EngineEvent::MediaActivityChanged {
                    view_id,
                    audible,
                    webrtc_active,
                    pip_active,
                } => {
                    let Some(&tab_id) = self.view_to_tab.get(&view_id) else {
                        report.ignored_stale_events += 1;
                        continue;
                    };
                    let now = self.now_monotonic();
                    if let Some(tab) = self.tabs.get_mut(&tab_id) {
                        if tab.lifecycle.audible || audible {
                            tab.lifecycle.last_media_active_at = Some(now);
                        }
                        tab.lifecycle.audible = audible;
                        tab.lifecycle.webrtc = webrtc_active;
                        tab.lifecycle.pip = pip_active;
                    }
                }
                EngineEvent::DownloadStateChanged {
                    view_id,
                    download_id,
                    active,
                } => {
                    let Some(&tab_id) = self.view_to_tab.get(&view_id) else {
                        report.ignored_stale_events += 1;
                        continue;
                    };
                    if let Some(tab) = self.tabs.get_mut(&tab_id) {
                        if active {
                            tab.lifecycle.active_downloads.insert(download_id);
                        } else {
                            tab.lifecycle.active_downloads.remove(&download_id);
                        }
                    }
                }
                EngineEvent::DraftHintChanged {
                    view_id,
                    document_id,
                    possibly_dirty,
                } => {
                    let Some(&tab_id) = self.view_to_tab.get(&view_id) else {
                        report.ignored_stale_events += 1;
                        continue;
                    };
                    if let Some(tab) = self.tabs.get_mut(&tab_id) {
                        if tab.current_document_id != Some(document_id) {
                            report.ignored_stale_events += 1;
                            continue;
                        }
                        // Per docs/memory.md §2.3: a missing/false hint cannot clear a mark.
                        if possibly_dirty {
                            tab.lifecycle.active_draft = true;
                        }
                    }
                }
            }
        }
        Ok(report)
    }

    fn apply_navigation_commit(
        &mut self,
        commit: NavigationCommit,
        report: &mut EventProcessReport,
    ) {
        let Some(&tab_id) = self.view_to_tab.get(&commit.view_id) else {
            report.ignored_stale_events += 1;
            return;
        };
        let Some(tab) = self.tabs.get_mut(&tab_id) else {
            report.ignored_stale_events += 1;
            return;
        };
        // Reject stale or duplicate document generations.
        if let Some(current_doc) = tab.current_document_id
            && commit.document_id <= current_doc
        {
            report.ignored_stale_events += 1;
            return;
        }

        tab.current_document_id = Some(commit.document_id);
        tab.current_url = commit.url.clone();
        tab.title = commit.title.clone();
        tab.is_loading = false;
        tab.has_post_data = commit.has_post_data;
        tab.can_go_back = commit.can_go_back;
        tab.can_go_forward = commit.can_go_forward;
        tab.crashed = false;
        let pin_id = tab.pin_id;
        let gpin_id = tab.global_pin_id;

        // Sync pin current_url while strictly preserving independent `home_url`.
        if let Some(pid) = pin_id
            && let Some(pin) = self.pins.get_mut(&pid)
        {
            pin.current_url = commit.url.clone();
            pin.title = commit.title.clone();
        }
        if let Some(gpid) = gpin_id
            && let Some(gpin) = self.global_pins.iter_mut().find(|g| g.id == gpid)
        {
            gpin.current_url = commit.url;
            gpin.title = commit.title;
        }
        report.applied_commits.push((tab_id, commit.document_id));
    }

    // -------------------------------------------------------------------------
    // Internal Presentation & Engine Helpers
    // -------------------------------------------------------------------------

    fn ensure_context_for_profile(
        &mut self,
        profile_id: ProfileId,
        engine: &mut dyn Engine,
    ) -> Result<ContextId, CoreError> {
        if let Some(&ctx_id) = self.profile_contexts.get(&profile_id) {
            return Ok(ctx_id);
        }
        let profile = self
            .profiles
            .get(&profile_id)
            .ok_or(CoreError::UnknownProfile(profile_id))?;
        let kind = match profile.kind {
            ProfileKind::Human => ContextKind::Persistent {
                storage_key: profile
                    .storage_key
                    .clone()
                    .unwrap_or_else(|| profile_id.to_string()),
            },
            ProfileKind::Private => ContextKind::Private,
        };
        let ctx_id = engine.create_context(ContextSpec { profile_id, kind })?;
        self.profile_contexts.insert(profile_id, ctx_id);
        Ok(ctx_id)
    }

    fn present_tab_as_focused(
        &mut self,
        tab_id: TabId,
        engine: &mut dyn Engine,
    ) -> Result<(), CoreError> {
        let now = self.now_monotonic();
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.desired = TabLifecycleTier::T0Focused;
            tab.lifecycle.hidden_since = None;
            tab.lifecycle.last_focused_at = now;
            if matches!(
                tab.lifecycle.pending,
                Some(PendingLifecycleOp::ClosingForHibernation { .. })
            ) {
                // Cooperative close already in flight; reopen automatically once `ViewClosed` arrives.
                return Ok(());
            }
        }
        let view_id = self.wake_tab(tab_id, engine)?;
        let rev = engine.bump_activity_revision(view_id)?;
        engine.apply_lifecycle_op(view_id, TabLifecycleOp::Show)?;
        engine.apply_lifecycle_op(view_id, TabLifecycleOp::SetFocus(true))?;
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.activity_revision = rev;
            tab.lifecycle.observed = TabLifecycleTier::T0Focused;
            tab.lifecycle.desired = TabLifecycleTier::T0Focused;
            tab.lifecycle.hidden_since = None;
            tab.lifecycle.pending = None;
        }
        Ok(())
    }

    fn present_tab_as_visible_unfocused(
        &mut self,
        tab_id: TabId,
        engine: &mut dyn Engine,
    ) -> Result<(), CoreError> {
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.desired = TabLifecycleTier::T1VisibleUnfocused;
            tab.lifecycle.hidden_since = None;
            if matches!(
                tab.lifecycle.pending,
                Some(PendingLifecycleOp::ClosingForHibernation { .. })
            ) {
                return Ok(());
            }
        }
        let view_id = self.wake_tab(tab_id, engine)?;
        let rev = engine.bump_activity_revision(view_id)?;
        engine.apply_lifecycle_op(view_id, TabLifecycleOp::Show)?;
        engine.apply_lifecycle_op(view_id, TabLifecycleOp::SetFocus(false))?;
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.lifecycle.activity_revision = rev;
            tab.lifecycle.observed = TabLifecycleTier::T1VisibleUnfocused;
            tab.lifecycle.desired = TabLifecycleTier::T1VisibleUnfocused;
            tab.lifecycle.hidden_since = None;
            tab.lifecycle.pending = None;
        }
        Ok(())
    }

    fn set_tab_visible_unfocused(
        &mut self,
        tab_id: TabId,
        engine: &mut dyn Engine,
    ) -> Result<(), CoreError> {
        let Some(tab) = self.tabs.get_mut(&tab_id) else {
            return Ok(());
        };
        tab.lifecycle.desired = TabLifecycleTier::T1VisibleUnfocused;
        if let Some(view_id) = tab.view_id {
            engine.apply_lifecycle_op(view_id, TabLifecycleOp::SetFocus(false))?;
            tab.lifecycle.observed = TabLifecycleTier::T1VisibleUnfocused;
        }
        Ok(())
    }

    fn hide_tab(&mut self, tab_id: TabId, engine: &mut dyn Engine) -> Result<(), CoreError> {
        let now = self.now_monotonic();
        let Some(tab) = self.tabs.get_mut(&tab_id) else {
            return Ok(());
        };
        if let Some(view_id) = tab.view_id {
            engine.apply_lifecycle_op(view_id, TabLifecycleOp::SetFocus(false))?;
            engine.apply_lifecycle_op(view_id, TabLifecycleOp::Hide)?;
            tab.lifecycle.observed = TabLifecycleTier::T2Hidden;
            tab.lifecycle.desired = TabLifecycleTier::T2Hidden;
            tab.lifecycle.hidden_since = Some(now);
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Global State Machine Invariant Verification
    // -------------------------------------------------------------------------

    /// Verify every structural, ownership, depth, ratio, and lifecycle invariant.
    ///
    /// Intended for exhaustive assertion in headless unit tests.
    pub fn validate_invariants(&self) -> Result<(), String> {
        // 1. Single-live-owner across windows and ContentSlots.
        let mut owned_tabs = BTreeMap::<TabId, WindowId>::new();
        let mut displayed_tabs = BTreeSet::<TabId>::new();
        let mut seen_views = BTreeSet::<ViewId>::new();

        for (win_id, win) in &self.windows {
            for &tab_id in &win.tabs {
                let tab = self
                    .tabs
                    .get(&tab_id)
                    .ok_or_else(|| format!("window {win_id} lists missing tab {tab_id}"))?;
                if tab.window_id != *win_id {
                    return Err(format!(
                        "tab {tab_id} window_id={} disagrees with containing window {win_id}",
                        tab.window_id
                    ));
                }
                if let Some(prev_win) = owned_tabs.insert(tab_id, *win_id) {
                    return Err(format!(
                        "tab {tab_id} owned by multiple windows ({prev_win} and {win_id})"
                    ));
                }
                if tab.is_private != win.is_private() {
                    return Err(format!(
                        "privacy boundary violated for tab {tab_id} in window {win_id}"
                    ));
                }
            }

            if let Some(slot) = &win.slot {
                match *slot {
                    ContentSlot::Single(tab_id) => {
                        if !win.tabs.contains(&tab_id) {
                            return Err(format!(
                                "window {win_id} Single slot tab {tab_id} not in window.tabs"
                            ));
                        }
                        if !displayed_tabs.insert(tab_id) {
                            return Err(format!(
                                "tab {tab_id} displayed in more than one window slot"
                            ));
                        }
                    }
                    ContentSlot::Split {
                        pair_id,
                        ratio,
                        primary,
                        secondary,
                        ..
                    } => {
                        if primary == secondary {
                            return Err(format!("split {pair_id} has duplicate tab {primary}"));
                        }
                        if !(MIN_SPLIT_RATIO..=MAX_SPLIT_RATIO).contains(&ratio) {
                            return Err(format!(
                                "split {pair_id} ratio {ratio} outside {MIN_SPLIT_RATIO}..={MAX_SPLIT_RATIO}"
                            ));
                        }
                        if !self.split_pairs.contains_key(&pair_id) {
                            return Err(format!("slot references missing split pair {pair_id}"));
                        }
                        for tid in [primary, secondary] {
                            if !win.tabs.contains(&tid) {
                                return Err(format!(
                                    "split {pair_id} pane {tid} missing from window {win_id}"
                                ));
                            }
                            if !displayed_tabs.insert(tid) {
                                return Err(format!(
                                    "tab {tid} displayed in more than one ContentSlot"
                                ));
                            }
                        }
                    }
                }
            }
        }

        // 2. Every tab belongs to an existing window, valid profile, unique ViewId,
        //    and consistent lifecycle tier vs visibility.
        for (tab_id, tab) in &self.tabs {
            if !owned_tabs.contains_key(tab_id) {
                return Err(format!("orphan tab {tab_id} not present in any window"));
            }
            if !self.profiles.contains_key(&tab.profile_id) {
                return Err(format!(
                    "tab {tab_id} references unknown profile {}",
                    tab.profile_id
                ));
            }
            if let Some(vid) = tab.view_id {
                if !seen_views.insert(vid) {
                    return Err(format!("duplicate live ViewId {vid} across tabs"));
                }
                if tab.lifecycle.observed.is_unloaded() {
                    return Err(format!(
                        "tab {tab_id} in unloaded tier {:?} still holds live view {vid}",
                        tab.lifecycle.observed
                    ));
                }
            }
            let is_displayed = displayed_tabs.contains(tab_id);
            if tab.lifecycle.observed.is_visible() && !is_displayed {
                return Err(format!(
                    "tab {tab_id} has visible tier {:?} but is not in any window ContentSlot",
                    tab.lifecycle.observed
                ));
            }
        }

        // 3. Pinned Folder depth cap <= 2 and acyclicity.
        for (&folder_id, folder) in &self.folders {
            let mut depth = 1u8;
            let mut cursor = folder.parent_folder_id;
            let mut visited = BTreeSet::from([folder_id]);
            while let Some(pid) = cursor {
                if !visited.insert(pid) {
                    return Err(format!("folder cycle detected at {folder_id}"));
                }
                depth = depth.saturating_add(1);
                if depth > MAX_FOLDER_DEPTH {
                    return Err(format!(
                        "folder {folder_id} depth {depth} exceeds max {MAX_FOLDER_DEPTH}"
                    ));
                }
                cursor = self.folders.get(&pid).and_then(|f| f.parent_folder_id);
            }
        }

        // 4. Global Pin bound.
        if self.global_pins.len() > self.config.global_pins_max {
            return Err(format!(
                "global_pins count {} exceeds max {}",
                self.global_pins.len(),
                self.config.global_pins_max
            ));
        }

        Ok(())
    }
}

impl Default for BrowserState {
    fn default() -> Self {
        Self::new()
    }
}

fn sanitize_storage_key(name: &str, id: ProfileId) -> String {
    let mut slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    slug = slug.trim_matches('-').to_owned();
    if slug.is_empty() {
        id.to_string()
    } else {
        format!("{slug}-{}", id.as_ulid())
    }
}

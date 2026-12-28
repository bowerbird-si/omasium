//! Unified Omasium action catalog (`docs/cli.md`, `docs/organization.md`,
//! `docs/windows.md`, `docs/right-panel.md`, `docs/shield.md`,
//! `docs/downloads-media.md`, `docs/auth-extensions.md`, `docs/routing-peek.md`,
//! `docs/memory.md`, `docs/reader.md`, `docs/sync.md`).

use crate::types::{
    ActionAvailability, ActionDomain, ActionId, ActionSpec, AuthorityRequirement, ConfirmationRule,
    ParamSpec, ParamType, PrivateWindowPolicy, TargetKind,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use thiserror::Error;

/// Errors returned when modifying an [`ActionCatalog`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum CatalogError {
    #[error("duplicate action registration for '{0}'")]
    DuplicateAction(ActionId),
}

/// Canonical registry of all Omasium actions shared by UI, CLI, broker, and Lua.
#[derive(Clone, Debug)]
pub struct ActionCatalog {
    actions: BTreeMap<ActionId, ActionSpec>,
}

impl ActionCatalog {
    /// Return a reference to the process-wide immutable standard catalog.
    #[must_use]
    pub fn standard() -> &'static Self {
        static STANDARD: OnceLock<ActionCatalog> = OnceLock::new();
        STANDARD.get_or_init(Self::build_standard)
    }

    /// Construct an empty catalog (useful for isolated tests or custom extensions).
    #[must_use]
    pub fn empty() -> Self {
        Self {
            actions: BTreeMap::new(),
        }
    }

    /// Register a single [`ActionSpec`], rejecting duplicate [`ActionId`] values.
    pub fn register(&mut self, spec: ActionSpec) -> Result<(), CatalogError> {
        if self.actions.contains_key(&spec.id) {
            return Err(CatalogError::DuplicateAction(spec.id));
        }
        self.actions.insert(spec.id.clone(), spec);
        Ok(())
    }

    /// Look up an action specification by exact ID string.
    #[must_use]
    pub fn describe(&self, id: &str) -> Option<&ActionSpec> {
        ActionId::try_new(id)
            .ok()
            .and_then(|aid| self.actions.get(&aid))
    }

    /// Look up an action specification by validated [`ActionId`].
    #[must_use]
    pub fn get(&self, id: &ActionId) -> Option<&ActionSpec> {
        self.actions.get(id)
    }

    /// Return all registered action specifications in canonical sorted ID order.
    #[must_use]
    pub fn list(&self) -> Vec<&ActionSpec> {
        self.actions.values().collect()
    }

    /// Return all registered actions within a given [`ActionDomain`].
    #[must_use]
    pub fn list_by_domain(&self, domain: ActionDomain) -> Vec<&ActionSpec> {
        self.actions
            .values()
            .filter(|spec| spec.domain == domain)
            .collect()
    }

    /// Number of registered actions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.actions.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }

    fn build_standard() -> Self {
        let mut cat = Self::empty();
        let specs = [
            register_discovery_actions(),
            register_window_and_tab_actions(),
            register_split_and_detach_actions(),
            register_organization_actions(),
            register_panel_actions(),
            register_reader_bookmark_note_actions(),
            register_shield_actions(),
            register_routing_and_peek_actions(),
            register_downloads_media_pip_actions(),
            register_memory_actions(),
            register_auth_and_extension_actions(),
            register_sync_and_supervision_actions(),
        ]
        .into_iter()
        .flatten();

        for spec in specs {
            cat.register(spec)
                .expect("standard action catalog must not contain duplicate IDs");
        }
        cat
    }
}

impl Default for ActionCatalog {
    fn default() -> Self {
        Self::build_standard()
    }
}

struct SpecBuilder {
    spec: ActionSpec,
}

impl SpecBuilder {
    fn new(id: &str, domain: ActionDomain, summary: &str, authority: AuthorityRequirement) -> Self {
        let (
            confirmation,
            owner_callable,
            human_decision_only,
            forbids_ext,
            allows_org,
            allows_loan,
        ) = match authority {
            AuthorityRequirement::PublicDiscovery => {
                (ConfirmationRule::None, true, false, false, true, true)
            }
            AuthorityRequirement::OwnerOnly => {
                (ConfirmationRule::None, true, false, true, false, false)
            }
            AuthorityRequirement::OwnerOrOrganizeGrant => (
                ConfirmationRule::ExternalApproval,
                true,
                false,
                false,
                true,
                false,
            ),
            AuthorityRequirement::OwnerOrApprovedGrant => (
                ConfirmationRule::ExternalApproval,
                true,
                false,
                false,
                false,
                false,
            ),
            AuthorityRequirement::SessionRead => {
                (ConfirmationRule::None, true, false, false, false, false)
            }
            AuthorityRequirement::HumanDecisionOnly => (
                ConfirmationRule::HumanDecisionOnly,
                false,
                true,
                true,
                false,
                false,
            ),
        };

        Self {
            spec: ActionSpec {
                id: ActionId::new(id),
                domain,
                summary: summary.to_owned(),
                description: summary.to_owned(),
                targets: vec![TargetKind::Browser],
                authority,
                confirmation,
                private_window_policy: PrivateWindowPolicy::OwnerOnly,
                owner_callable,
                human_decision_only,
                forbids_external_clients: forbids_ext,
                allows_organize_grant: allows_org,
                allows_loan,
                cancellable: false,
                availability: ActionAvailability::Shipped,
                default_shortcut: None,
                required_capability: None,
                params: Vec::new(),
                result_schema: json!({ "type": "object" }),
                emitted_events: Vec::new(),
                examples: vec![format!("omasium call {id}")],
            },
        }
    }

    fn desc(mut self, d: &str) -> Self {
        self.spec.description = d.to_owned();
        self
    }

    fn targets(mut self, targets: &[TargetKind]) -> Self {
        self.spec.targets = targets.to_vec();
        self
    }

    fn confirmation(mut self, rule: ConfirmationRule) -> Self {
        self.spec.confirmation = rule;
        self
    }

    fn shortcut(mut self, chord: &str) -> Self {
        self.spec.default_shortcut = Some(chord.to_owned());
        self
    }

    fn param(mut self, name: &str, ty: ParamType, required: bool, desc: &str) -> Self {
        self.spec.params.push(ParamSpec {
            name: name.to_owned(),
            param_type: ty,
            required,
            description: desc.to_owned(),
            default_value: None,
        });
        self
    }

    fn result(mut self, schema: Value) -> Self {
        self.spec.result_schema = schema;
        self
    }

    fn events(mut self, events: &[&str]) -> Self {
        self.spec.emitted_events = events.iter().map(|s| (*s).to_owned()).collect();
        self
    }

    fn example(mut self, ex: &str) -> Self {
        self.spec.examples = vec![ex.to_owned()];
        self
    }

    fn private_policy(mut self, policy: PrivateWindowPolicy) -> Self {
        self.spec.private_window_policy = policy;
        self
    }

    fn availability(mut self, avail: ActionAvailability) -> Self {
        self.spec.availability = avail;
        self
    }

    fn capability(mut self, cap: &str) -> Self {
        self.spec.required_capability = Some(cap.to_owned());
        self
    }

    fn cancellable(mut self) -> Self {
        self.spec.cancellable = true;
        self
    }

    fn allows_loan(mut self) -> Self {
        self.spec.allows_loan = true;
        self
    }

    fn forbids_external(mut self, forbid: bool) -> Self {
        self.spec.forbids_external_clients = forbid;
        self
    }

    fn build(self) -> ActionSpec {
        self.spec
    }
}

fn register_discovery_actions() -> Vec<ActionSpec> {
    vec![
        SpecBuilder::new(
            "commands",
            ActionDomain::Discovery,
            "List public action definitions in the unified catalog",
            AuthorityRequirement::PublicDiscovery,
        )
        .targets(&[TargetKind::None])
        .param("domain", ParamType::String, false, "Optional domain filter")
        .result(json!({ "type": "object", "properties": { "actions": { "type": "array" } } }))
        .example("omasium commands --json")
        .build(),
        SpecBuilder::new(
            "describe",
            ActionDomain::Discovery,
            "Describe parameters, targets, authority, events, and examples for an action",
            AuthorityRequirement::PublicDiscovery,
        )
        .targets(&[TargetKind::None])
        .param("action", ParamType::String, true, "Action ID to describe")
        .result(json!({ "type": "object", "properties": { "spec": { "type": "object" } } }))
        .example("omasium describe tab.open --json")
        .build(),
        SpecBuilder::new(
            "capabilities",
            ActionDomain::Discovery,
            "Report engine capabilities separately from current session permissions",
            AuthorityRequirement::PublicDiscovery,
        )
        .targets(&[TargetKind::None, TargetKind::Tab])
        .result(json!({ "type": "object", "properties": { "engine": { "type": "object" }, "session": { "type": "object" } } }))
        .example("omasium capabilities --json")
        .build(),
    ]
}

fn register_window_and_tab_actions() -> Vec<ActionSpec> {
    vec![
        SpecBuilder::new(
            "window.open",
            ActionDomain::Window,
            "Open a new ordinary browser window",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser, TargetKind::Workspace])
        .shortcut("Ctrl+N")
        .param("workspace_id", ParamType::String, false, "Optional workspace ID to attach")
        .result(json!({ "type": "object", "properties": { "window_id": { "type": "string" } } }))
        .events(&["window.opened"])
        .example("omasium call window.open --json")
        .build(),
        SpecBuilder::new(
            "window.open_private",
            ActionDomain::Window,
            "Open a new ephemeral Private window",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .shortcut("Ctrl+Shift+N")
        .result(json!({ "type": "object", "properties": { "window_id": { "type": "string" } } }))
        .events(&["window.opened"])
        .example("omasium call window.open_private --json")
        .build(),
        SpecBuilder::new(
            "window.list",
            ActionDomain::Window,
            "List windows visible to the current caller (Private windows excluded for non-owners)",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Browser])
        .result(json!({ "type": "object", "properties": { "windows": { "type": "array" } } }))
        .example("omasium call window.list --json")
        .build(),
        SpecBuilder::new(
            "window.focus",
            ActionDomain::Window,
            "Focus an existing browser window",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Window])
        .events(&["window.focused"])
        .build(),
        SpecBuilder::new(
            "window.close",
            ActionDomain::Window,
            "Close a browser window and its tabs",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Window])
        .events(&["window.closed"])
        .build(),
        SpecBuilder::new(
            "rail.toggle",
            ActionDomain::Window,
            "Fold or unfold a window's vertical left rail",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Window])
        .shortcut("Ctrl+Shift+B")
        .param("folded", ParamType::Boolean, false, "Explicit fold state; toggles if omitted")
        .events(&["rail.toggled"])
        .example("omasium call rail.toggle --window w1")
        .build(),
        SpecBuilder::new(
            "shell.ui_tree",
            ActionDomain::Window,
            "Inspect a structured JSON snapshot of the live browser chrome tree",
            AuthorityRequirement::OwnerOnly,
        )
        .desc("Returns deterministic window layout geometry, active overlays/modals, tab summaries, and a hierarchical chrome node tree for owner-only testing and diagnostics.")
        .targets(&[TargetKind::Window, TargetKind::Browser])
        .param(
            "include_tabs",
            ParamType::Boolean,
            false,
            "Include per-tab summaries in the chrome snapshot (default true)",
        )
        .result(json!({
            "type": "object",
            "properties": {
                "schema_version": { "type": "integer" },
                "source": { "type": "string" },
                "window": { "type": "object" },
                "layout": { "type": "object" },
                "overlays": { "type": "object" },
                "tabs": { "type": "array" },
                "root": { "type": "object" }
            }
        }))
        .example("omasium call shell.ui_tree --json")
        .build(),
        SpecBuilder::new(
            "tab.open",
            ActionDomain::Tab,
            "Open a new tab in a window and navigate to a URL",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Window])
        .shortcut("Ctrl+T")
        .param("url", ParamType::String, true, "Initial URL to open")
        .param("activate", ParamType::Boolean, false, "Activate the newly opened tab (default true)")
        .param("background", ParamType::Boolean, false, "Open in background without taking focus")
        .param("cold", ParamType::Boolean, false, "Create as T5 Cold metadata without waking a view")
        .param("title", ParamType::String, false, "Optional initial title")
        .param("opener_tab_id", ParamType::String, false, "Optional parent opener TabId")
        .result(json!({ "type": "object", "properties": { "tab_id": { "type": "string" }, "window_id": { "type": "string" } } }))
        .events(&["tab.opened"])
        .example("omasium open https://omasium.dev --json")
        .build(),
        SpecBuilder::new(
            "tab.activate",
            ActionDomain::Tab,
            "Activate and focus an existing tab (waking frozen/cold tabs if needed)",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .result(json!({ "type": "object", "properties": { "tab_id": { "type": "string" }, "window_id": { "type": "string" } } }))
        .events(&["tab.activated"])
        .example("omasium call tab.activate --tab tab_01...")
        .build(),
        SpecBuilder::new(
            "tab.close",
            ActionDomain::Tab,
            "Close an existing tab and return focus to its split sibling, opener, or MRU tab",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .shortcut("Ctrl+W")
        .result(json!({ "type": "object", "properties": { "closed_tab_id": { "type": "string" }, "next_focused_tab_id": { "type": ["string", "null"] } } }))
        .events(&["tab.closed"])
        .example("omasium call tab.close --tab tab_01...")
        .build(),
        SpecBuilder::new(
            "tab.reload",
            ActionDomain::Tab,
            "Reload a live tab, committing a fresh document identity",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .shortcut("Ctrl+R")
        .cancellable()
        .events(&["tab.reloaded"])
        .build(),
        SpecBuilder::new(
            "tab.navigate",
            ActionDomain::Tab,
            "Navigate an existing tab to a new URL",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .param("url", ParamType::String, true, "Destination URL")
        .cancellable()
        .events(&["tab.navigated"])
        .build(),
        SpecBuilder::new(
            "tab.back",
            ActionDomain::Tab,
            "Navigate backward in a tab's history",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .shortcut("Alt+Left")
        .build(),
        SpecBuilder::new(
            "tab.forward",
            ActionDomain::Tab,
            "Navigate forward in a tab's history",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .shortcut("Alt+Right")
        .build(),
        SpecBuilder::new(
            "tab.stop",
            ActionDomain::Tab,
            "Stop an in-flight navigation on a tab",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .shortcut("Escape")
        .build(),
        SpecBuilder::new(
            "tab.list",
            ActionDomain::Tab,
            "List tab metadata visible to the caller (no cookies, DOM, or Private tabs for non-owners)",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Browser, TargetKind::Window, TargetKind::Workspace])
        .result(json!({ "type": "object", "properties": { "tabs": { "type": "array" } } }))
        .build(),
        SpecBuilder::new(
            "tab.open_beside",
            ActionDomain::Tab,
            "Open a URL beside the current tab in a detached tiled window",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab, TargetKind::Window])
        .param("url", ParamType::String, true, "URL to open beside")
        .events(&["window.opened", "tab.opened"])
        .example("omasium call tab.open_beside --tab t12 --url https://docs.rs/")
        .build(),
        SpecBuilder::new(
            "tab.move",
            ActionDomain::Tab,
            "Move a tab into a folder (or null to ungroup) or another window",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Tab])
        .param(
            "folder_id",
            ParamType::String,
            false,
            "Optional target folder ID (or null to ungroup from folder)",
        )
        .param("window_id", ParamType::String, false, "Optional target window ID (owner-only)")
        .events(&["tab.moved"])
        .build(),
        SpecBuilder::new(
            "tab.reorder",
            ActionDomain::Tab,
            "Reorder a tab within its window's tab list without changing its stable TabId",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Tab, TargetKind::Window])
        .param("index", ParamType::Integer, true, "New zero-based position in the window")
        .events(&["tab.reordered"])
        .build(),
        SpecBuilder::new(
            "tab.close_children",
            ActionDomain::Tab,
            "Close non-protected tabs opened from a parent tab",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Tab])
        .events(&["tab.closed"])
        .build(),
    ]
}

fn register_split_and_detach_actions() -> Vec<ActionSpec> {
    vec![
        SpecBuilder::new(
            "tab.detach",
            ActionDomain::Split,
            "Detach a tab into a real window with zero reload and optional auto-folded rail",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab])
        .shortcut("Ctrl+Shift+O")
        .param("fold_rail", ParamType::Boolean, false, "Fold left rail in detached window (defaults to config)")
        .result(json!({ "type": "object", "properties": { "window_id": { "type": "string" }, "tab_id": { "type": "string" }, "rail_folded": { "type": "boolean" } } }))
        .events(&["tab.detached", "window.opened"])
        .example("omasium call tab.detach --tab tab_01... --fold-rail true")
        .build(),
        SpecBuilder::new(
            "tab.attach",
            ActionDomain::Split,
            "Re-attach a tab into a target window as an ordinary tab or 2-pane split (zero reload)",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab, TargetKind::Window])
        .shortcut("Ctrl+Shift+I")
        .param("window_id", ParamType::String, true, "Destination WindowId")
        .param("mode", ParamType::String, false, "'tab' (default) or 'split'")
        .param("axis", ParamType::String, false, "'horizontal' or 'vertical' when mode='split'")
        .param("ratio", ParamType::Float, false, "Split ratio clamped to 0.25..=0.75")
        .events(&["tab.attached"])
        .example("omasium call tab.attach --tab t12 --window w1 --as split")
        .build(),
        SpecBuilder::new(
            "tab.split",
            ActionDomain::Split,
            "Pair two tabs inside a window into a bounded 2-pane split",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Window, TargetKind::Tab])
        .shortcut("Ctrl+Shift+V")
        .param("primary_tab_id", ParamType::String, true, "Primary pane TabId")
        .param("secondary_tab_id", ParamType::String, true, "Secondary pane TabId")
        .param("axis", ParamType::String, false, "'horizontal' (default) or 'vertical'")
        .param("ratio", ParamType::Float, false, "Split ratio clamped to 0.25..=0.75")
        .param("focused", ParamType::String, false, "'primary' or 'secondary' (default)")
        .result(json!({ "type": "object", "properties": { "pair_id": { "type": "string" }, "axis": { "type": "string" }, "ratio": { "type": "number" } } }))
        .events(&["split.created"])
        .example("omasium call tab.split --tabs t12,t14 --axis horizontal --ratio 0.55")
        .build(),
        SpecBuilder::new(
            "tab.swap_panes",
            ActionDomain::Split,
            "Swap primary and secondary panes of a window's 2-pane split",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Window])
        .shortcut("Ctrl+Alt+X")
        .events(&["split.swapped"])
        .build(),
        SpecBuilder::new(
            "tab.flip_split",
            ActionDomain::Split,
            "Toggle a 2-pane split between horizontal and vertical axes",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Window])
        .shortcut("Ctrl+Alt+/")
        .events(&["split.flipped"])
        .build(),
        SpecBuilder::new(
            "tab.unsplit",
            ActionDomain::Split,
            "Dissolve a window's 2-pane split back into two adjacent tabs",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Window])
        .shortcut("Ctrl+Alt+U")
        .events(&["split.dissolved"])
        .build(),
        SpecBuilder::new(
            "tab.focus_pane",
            ActionDomain::Split,
            "Move focus between primary and secondary split panes",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Window, TargetKind::Pane])
        .shortcut("Ctrl+Alt+Left")
        .param("pane", ParamType::String, true, "'primary' or 'secondary'")
        .events(&["tab.activated"])
        .build(),
        SpecBuilder::new(
            "tab.split_ratio",
            ActionDomain::Split,
            "Adjust or reset a 2-pane split divider ratio (clamped 0.25..=0.75)",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Window])
        .param("ratio", ParamType::Float, false, "New ratio (resets to 0.5 when omitted)")
        .events(&["split.resized"])
        .build(),
    ]
}

fn register_organization_actions() -> Vec<ActionSpec> {
    vec![
        // Pins
        SpecBuilder::new(
            "pin.add",
            ActionDomain::Organization,
            "Add a persistent pin (cold metadata or from an existing tab)",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Workspace, TargetKind::Window, TargetKind::Folder, TargetKind::Tab])
        .param("title", ParamType::String, false, "Pin display title")
        .param("home_url", ParamType::String, false, "Saved home URL")
        .param("folder_id", ParamType::String, false, "Optional containing FolderId")
        .events(&["pin.added"])
        .build(),
        SpecBuilder::new(
            "pin.remove",
            ActionDomain::Organization,
            "Remove a persistent pin (leaving any live tab as an ordinary open tab)",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Pin])
        .events(&["pin.removed"])
        .build(),
        SpecBuilder::new(
            "pin.set_home",
            ActionDomain::Organization,
            "Update a pin's saved home URL independently of its current navigated URL",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Pin])
        .param("home_url", ParamType::String, true, "New home URL")
        .events(&["pin.updated"])
        .build(),
        SpecBuilder::new(
            "pin.reset",
            ActionDomain::Organization,
            "Reset a pin back to its saved home URL",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Pin])
        .events(&["pin.reset"])
        .build(),
        SpecBuilder::new(
            "pin.move",
            ActionDomain::Organization,
            "Move a pin into a folder or back to top-level",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Pin])
        .param("folder_id", ParamType::String, false, "Target FolderId (null/omitted for top-level)")
        .events(&["pin.moved"])
        .build(),
        SpecBuilder::new(
            "pin.activate",
            ActionDomain::Organization,
            "Wake or focus a persistent pin inside a window",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Pin, TargetKind::Window])
        .events(&["tab.activated"])
        .build(),
        // Global Pins
        SpecBuilder::new(
            "global_pin.add",
            ActionDomain::Organization,
            "Add a bounded profile-bound Global Pin reachable across all workspaces",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Browser])
        .param("title", ParamType::String, true, "Global Pin title")
        .param("home_url", ParamType::String, true, "Global Pin home URL")
        .param("profile_id", ParamType::String, false, "Bound ProfileId (defaults to Main)")
        .events(&["global_pin.added"])
        .build(),
        SpecBuilder::new(
            "global_pin.remove",
            ActionDomain::Organization,
            "Remove a Global Pin",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::GlobalPin])
        .events(&["global_pin.removed"])
        .build(),
        SpecBuilder::new(
            "global_pin.reorder",
            ActionDomain::Organization,
            "Reorder a Global Pin slot",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::GlobalPin])
        .param("index", ParamType::Integer, true, "Target zero-based index")
        .events(&["global_pin.reordered"])
        .build(),
        SpecBuilder::new(
            "global_pin.set_profile",
            ActionDomain::Organization,
            "Bind a Global Pin to a specific human profile",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::GlobalPin, TargetKind::Profile])
        .events(&["global_pin.updated"])
        .build(),
        SpecBuilder::new(
            "global_pin.reset",
            ActionDomain::Organization,
            "Reset a Global Pin to its saved home URL",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::GlobalPin])
        .events(&["global_pin.reset"])
        .build(),
        // Pinned Folders
        SpecBuilder::new(
            "folder.create",
            ActionDomain::Organization,
            "Create a rail folder (enforcing hard depth <= 2)",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Workspace, TargetKind::Window])
        .param("title", ParamType::String, true, "Folder title")
        .param("parent_folder_id", ParamType::String, false, "Optional depth-1 parent FolderId")
        .param(
            "kind",
            ParamType::String,
            false,
            "'dynamic' (default rail tab folder), 'pinned', or 'stashed'",
        )
        .param("collapsed", ParamType::Boolean, false, "Initial collapsed state")
        .events(&["folder.created"])
        .build(),
        SpecBuilder::new(
            "folder.rename",
            ActionDomain::Organization,
            "Rename an existing Pinned Folder",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Folder])
        .param("title", ParamType::String, true, "New folder title")
        .events(&["folder.renamed"])
        .build(),
        SpecBuilder::new(
            "folder.move",
            ActionDomain::Organization,
            "Move a Pinned Folder under a new parent or to top-level (depth <= 2, acyclic)",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Folder])
        .param("parent_folder_id", ParamType::String, false, "New parent FolderId (null for top-level)")
        .events(&["folder.moved"])
        .build(),
        SpecBuilder::new(
            "folder.reorder",
            ActionDomain::Organization,
            "Reorder a rail folder within its parent scope",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Folder])
        .param("index", ParamType::Integer, true, "New zero-based index")
        .events(&["folder.reordered"])
        .build(),
        SpecBuilder::new(
            "folder.toggle",
            ActionDomain::Organization,
            "Toggle or set a Pinned Folder's collapsed state",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Folder])
        .param("collapsed", ParamType::Boolean, false, "Optional explicit collapsed value")
        .events(&["folder.toggled"])
        .build(),
        SpecBuilder::new(
            "folder.delete",
            ActionDomain::Organization,
            "Delete a Pinned Folder and unlink its pins",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Folder])
        .events(&["folder.deleted"])
        .build(),
        SpecBuilder::new(
            "folder.reset_pins",
            ActionDomain::Organization,
            "Reset every pin inside a Pinned Folder to its saved home URL",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Folder])
        .events(&["folder.pins_reset"])
        .build(),
        SpecBuilder::new(
            "folder.hibernate",
            ActionDomain::Organization,
            "Hibernate eligible non-protected live tabs inside a Pinned Folder",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Folder])
        .events(&["folder.hibernated"])
        .build(),
        SpecBuilder::new(
            "folder.sync_items",
            ActionDomain::Organization,
            "Populate or synchronize a Dynamic Live Folder from Lua or CLI items",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Folder])
        .param("items", ParamType::Array, true, "Ordered list of { title, url } items")
        .availability(ActionAvailability::Planned)
        .events(&["folder.synced"])
        .build(),
        // Organization Snapshot, Stash, Apply, Undo, Overview, Workspaces
        SpecBuilder::new(
            "organization.snapshot",
            ActionDomain::Organization,
            "Return a metadata-only JSON tree of non-private windows, workspaces, folders, pins, splits, and tabs",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Browser, TargetKind::Workspace, TargetKind::Window])
        .private_policy(PrivateWindowPolicy::NeverPrivate)
        .result(json!({ "type": "object", "properties": { "workspaces": { "type": "array" }, "windows": { "type": "array" }, "global_pins": { "type": "array" } } }))
        .example("omasium call organization.snapshot --workspace shell --json")
        .build(),
        SpecBuilder::new(
            "organization.stash",
            ActionDomain::Organization,
            "Quick Stash eligible ordinary tabs in a window into a collapsed Stashed folder (atomic & undoable)",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Window])
        .private_policy(PrivateWindowPolicy::NeverPrivate)
        .param("label", ParamType::String, false, "Optional stashed folder title")
        .result(json!({ "type": "object", "properties": { "batch_id": { "type": "string" }, "folder_id": { "type": "string" }, "stashed_tabs": { "type": "array" } } }))
        .events(&["organization.stashed"])
        .example("omasium call organization.stash --window win_01...")
        .build(),
        SpecBuilder::new(
            "workspace.stash_tabs",
            ActionDomain::Organization,
            "Alias for organization.stash sweeping eligible ordinary tabs into a collapsed Stashed folder",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Window, TargetKind::Workspace])
        .private_policy(PrivateWindowPolicy::NeverPrivate)
        .param("label", ParamType::String, false, "Optional stashed folder title")
        .events(&["organization.stashed"])
        .build(),
        SpecBuilder::new(
            "organization.apply",
            ActionDomain::Organization,
            "Atomically validate, preview (--dry-run), and apply a batch of organization operations",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Browser, TargetKind::Workspace, TargetKind::Window])
        .private_policy(PrivateWindowPolicy::NeverPrivate)
        .param("label", ParamType::String, false, "Transaction label")
        .param("ops", ParamType::Array, true, "Ordered array of OrgOp items")
        .param("dry_run", ParamType::Boolean, false, "Preview without mutating live state")
        .events(&["organization.applied"])
        .example("omasium call organization.apply --workspace shell --plan plan.json --dry-run")
        .build(),
        SpecBuilder::new(
            "organization.undo",
            ActionDomain::Organization,
            "Undo the most recent or specified atomic organization transaction in one step",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Browser, TargetKind::Batch])
        .shortcut("Ctrl+Z")
        .param("batch_id", ParamType::String, false, "Optional BatchId; undoes latest transaction if omitted")
        .result(json!({ "type": "object", "properties": { "undone_batch_id": { "type": "string" } } }))
        .events(&["organization.undone"])
        .example("omasium call organization.undo --batch batch_01...")
        .build(),
        SpecBuilder::new(
            "overview.toggle",
            ActionDomain::Organization,
            "Toggle Safari-style Tab Overview grid using cached thumbnails (zero cold tab wake-ups)",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Window])
        .shortcut("Ctrl+Shift+A")
        .availability(ActionAvailability::Planned)
        .events(&["overview.toggled"])
        .example("omasium call overview.toggle --window w1")
        .build(),
        SpecBuilder::new(
            "workspace.create",
            ActionDomain::Organization,
            "Create a named browser workspace with optional profile and project links",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .param("name", ParamType::String, true, "Unique workspace name")
        .param("profile_id", ParamType::String, false, "Optional assigned human ProfileId")
        .events(&["workspace.created"])
        .build(),
        SpecBuilder::new(
            "workspace.list",
            ActionDomain::Organization,
            "List configured workspaces and their assigned profiles",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Browser])
        .build(),
        SpecBuilder::new(
            "workspace.switch",
            ActionDomain::Organization,
            "Switch a window's active workspace",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Window, TargetKind::Workspace])
        .shortcut("Ctrl+Shift+J")
        .availability(ActionAvailability::Planned)
        .events(&["workspace.switched"])
        .build(),
        SpecBuilder::new(
            "workspace.assign_profile",
            ActionDomain::Organization,
            "Reassign a workspace's default profile for newly opened tabs",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Workspace, TargetKind::Profile])
        .events(&["workspace.updated"])
        .build(),
    ]
}

fn register_panel_actions() -> Vec<ActionSpec> {
    vec![
        SpecBuilder::new(
            "panel.toggle",
            ActionDomain::Panel,
            "Toggle the T3-style collapsible Right Panel at its last active tab",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Window])
        .shortcut("Ctrl+Alt+B")
        .availability(ActionAvailability::Planned)
        .events(&["panel.toggled"])
        .example("omasium call panel.toggle --window w1")
        .build(),
        SpecBuilder::new(
            "panel.open",
            ActionDomain::Panel,
            "Open the Right Panel directly to a surface tab (about, note, read, saved, agent)",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Window])
        .param(
            "tab",
            ParamType::String,
            true,
            "Panel tab: about | note | read | saved | agent",
        )
        .availability(ActionAvailability::Planned)
        .events(&["panel.opened"])
        .example("omasium call panel.open --tab note --window w1")
        .build(),
        SpecBuilder::new(
            "panel.maximize",
            ActionDomain::Panel,
            "Expand the active Right Panel surface across the content width",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Window])
        .shortcut("Ctrl+Alt+E")
        .availability(ActionAvailability::Planned)
        .events(&["panel.maximized"])
        .example("omasium call panel.maximize --window w1")
        .build(),
        SpecBuilder::new(
            "panel.restore",
            ActionDomain::Panel,
            "Restore a maximized Right Panel back to drawer width",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Window])
        .shortcut("Ctrl+Alt+E")
        .availability(ActionAvailability::Planned)
        .events(&["panel.restored"])
        .example("omasium call panel.restore --window w1")
        .build(),
    ]
}

fn register_reader_bookmark_note_actions() -> Vec<ActionSpec> {
    vec![
        // Reader & Extraction
        SpecBuilder::new(
            "reader.toggle",
            ActionDomain::Reader,
            "Toggle native Reader Mode for a tab",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab])
        .shortcut("Ctrl+Alt+R")
        .availability(ActionAvailability::Planned)
        .events(&["reader.toggled"])
        .build(),
        SpecBuilder::new(
            "reader.view",
            ActionDomain::Reader,
            "Switch Reader Mode between rendered, raw markdown, and live page views",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab])
        .shortcut("Ctrl+Alt+M")
        .param(
            "view",
            ParamType::String,
            true,
            "rendered | markdown | live",
        )
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "reader.mode",
            ActionDomain::Reader,
            "Switch Reader extraction scope between article and full page",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab])
        .param("mode", ParamType::String, true, "article | full")
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "reader.font_size",
            ActionDomain::Reader,
            "Adjust Reader typography font size",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab])
        .param("delta", ParamType::Integer, false, "Relative px delta")
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "page.copy_markdown",
            ActionDomain::Reader,
            "Copy active selection or extracted article as canonical GFM Markdown",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab])
        .shortcut("Ctrl+Shift+M")
        .param(
            "scope",
            ParamType::String,
            false,
            "auto | selection | article | full",
        )
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "page.extract_markdown",
            ActionDomain::Reader,
            "Extract visible page content as Markdown with ExtractionReport diagnostics",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .param(
            "mode",
            ParamType::String,
            false,
            "article | full | selection",
        )
        .availability(ActionAvailability::Shipped)
        .capability("supports_accessibility_tree")
        .build(),
        // Playwright-Grade Live Page Automation & Sandboxed Lua 5.4 Workflows (Phase 9)
        SpecBuilder::new(
            "page.screenshot",
            ActionDomain::Tab,
            "Save a viewport, element or bounded full-page capture to a new file",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab])
        .param("path",ParamType::String,true,"New absolute output path")
        .param("selector",ParamType::String,false,"Main document element selector")
        .param("full_page",ParamType::Boolean,false,"Use the entire document")
        .param("format",ParamType::String,false,"png or jpeg")
        .build(),
        SpecBuilder::new(
            "page.canvas_view",
            ActionDomain::Tab,
            "Explicitly consented, region-limited, in-memory single-frame view of a visible <canvas> element (no recording, no disk output)",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .confirmation(ConfirmationRule::AlwaysHumanConfirmation)
        .availability(ActionAvailability::Shipped)
        .param("ref", ParamType::String, false, "Optional snapshot ref (e.g. @e12) of the target <canvas>")
        .param("selector", ParamType::String, false, "CSS selector matching the target <canvas> (default: 'canvas')")
        .param("max_width", ParamType::Integer, false, "Maximum viewport-clipped width in CSS px (64–1280, default 1280)")
        .param("max_height", ParamType::Integer, false, "Maximum viewport-clipped height in CSS px (64–800, default 800)")
        .param("format", ParamType::String, false, "png or jpeg (default: png)")
        .param("reason", ParamType::String, false, "Short explanation shown in Omasium's canvas view consent dialog")
        .example("omasium-ctl call page.canvas_view --tab <tab_id> --request-approval --args '{\"selector\":\"canvas.kvm\",\"reason\":\"Read KVM boot status\"}'")
        .build(),
        SpecBuilder::new(
            "page.choose_file",
            ActionDomain::Tab,
            "Attach a single human-picked local file to a specific <input type=\"file\"> via an explicit OS picker grant bound to tab, origin, element and file",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .confirmation(ConfirmationRule::AlwaysHumanConfirmation)
        .availability(ActionAvailability::Shipped)
        .param("ref", ParamType::String, false, "Optional snapshot ref (e.g. @e8) of the target <input type=\"file\">")
        .param("selector", ParamType::String, false, "CSS selector matching the target <input type=\"file\"> (pierces open shadow DOM)")
        .param("name", ParamType::String, false, "Optional accessible name or label of the target file input")
        .param("reason", ParamType::String, false, "Short explanation shown in Omasium's file picker consent dialog")
        .example("omasium-ctl call page.choose_file --tab <tab_id> --request-approval --args '{\"selector\":\"input[type=file]\",\"reason\":\"Attach installer ISO\"}'")
        .build(),
        SpecBuilder::new(
            "page.snapshot",
            ActionDomain::Tab,
            "Inspect @eN refs, expanded controls, selected items and pagination. If truncated, follow next_offset",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .availability(ActionAvailability::Shipped)
        .param("offset",ParamType::Integer,false,"Zero-based offset into visible snapshot nodes")
        .param("limit",ParamType::Integer,false,"Visible nodes per page, 1–500 (default 240). Follow next_offset for more")
        .param("selector",ParamType::String,false,"Restrict the snapshot to matching CSS roots and their descendants")
        .example("omasium-ctl call page.snapshot --focused --json")
        .example("omasium-ctl call page.snapshot --args '{\"selector\":\"main\",\"offset\":0,\"limit\":100}'")
        .build(),
        SpecBuilder::new(
            "page.read_text",
            ActionDomain::Tab,
            "Read-only scoped rendered text across light DOM, open shadow roots, definition lists, tables, and modal dialogs with control states and sensitive-field masking",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .availability(ActionAvailability::Shipped)
        .param("scope", ParamType::String, false, "document | main | dialog (default: document)")
        .param("selector", ParamType::String, false, "CSS selector (pierces open shadow DOM) to scope text extraction")
        .param("ref", ParamType::String, false, "Snapshot ref (e.g. @e4) to scope text extraction to that subtree")
        .param("offset", ParamType::Integer, false, "Zero-based character offset for pagination (default 0)")
        .param("max_chars", ParamType::Integer, false, "Maximum characters to return (256–32768, default 12000)")
        .example("omasium-ctl call page.read_text --tab <tab_id> --args '{\"scope\":\"dialog\"}' --json")
        .build(),
        SpecBuilder::new(
            "page.select_option",
            ActionDomain::Tab,
            "Select an option by exact visible label on a native <select> (light or open shadow DOM) or ARIA combobox with post-selection readback",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .availability(ActionAvailability::Shipped)
        .param("label", ParamType::String, true, "Exact visible option label to select")
        .param("ref", ParamType::String, false, "Revision-pinned snapshot ref (e.g. @e5)")
        .param("selector", ParamType::String, false, "CSS selector (pierces open shadow DOM)")
        .param("role", ParamType::String, false, "ARIA role (e.g. combobox, listbox)")
        .param("name", ParamType::String, false, "Accessible name or label of the select/combobox")
        .param("timeout_ms", ParamType::Integer, false, "Actionability timeout in milliseconds")
        .example("omasium-ctl call page.select_option --tab <tab_id> --args '{\"role\":\"combobox\",\"name\":\"Storage\",\"label\":\"2 x 960 GB NVMe\"}'")
        .build(),
        SpecBuilder::new(
            "page.click",
            ActionDomain::Tab,
            "Click a live element using @eN ref, CSS selector, role+name, or text with 5-step actionability",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .param("ref", ParamType::String, false, "Revision-pinned snapshot ref (e.g. @e4)")
        .param("selector", ParamType::String, false, "CSS selector (pierces open shadow DOM)")
        .param("role", ParamType::String, false, "ARIA role (e.g. button, link, textbox)")
        .param("expanded", ParamType::Boolean, false, "Match the declared aria-expanded state for a role")
        .param("name", ParamType::String, false, "Accessible name filter when using role")
        .param("text", ParamType::String, false, "Visible text substring match")
        .param("timeout_ms", ParamType::Integer, false, "Actionability timeout in milliseconds")
        .param("force", ParamType::Boolean, false, "Bypass visibility/stability/hit-test checks")
        .availability(ActionAvailability::Shipped)
        .example("omasium-ctl call page.click --focused --args '{\"role\":\"button\",\"name\":\"Submit\"}'")
        .build(),
        SpecBuilder::new(
            "page.fill",
            ActionDomain::Tab,
            "Fill an editable input or textarea using @eN ref, CSS selector, role+name, or label",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .param("value", ParamType::String, true, "Replace the field text through Chromium input. An empty value clears only the editable draft")
        .param("ref", ParamType::String, false, "Revision-pinned snapshot ref (e.g. @e7)")
        .param("selector", ParamType::String, false, "CSS selector")
        .param("role", ParamType::String, false, "ARIA role (e.g. textbox, searchbox)")
        .param("expanded", ParamType::Boolean, false, "Match the declared aria-expanded state for a role")
        .param("name", ParamType::String, false, "Accessible name or label")
        .param("timeout_ms", ParamType::Integer, false, "Actionability timeout in milliseconds")
        .availability(ActionAvailability::Shipped)
        .example("omasium-ctl call page.fill --focused --args '{\"role\":\"textbox\",\"name\":\"Search\",\"value\":\"omasium\"}'")
        .build(),
        SpecBuilder::new(
            "page.press",
            ActionDomain::Tab,
            "Press a key such as ArrowDown on the active or matched control. Escape can clear multi-selects and is guarded",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .param("key", ParamType::String, true, "Key name (e.g. Enter, Escape, Tab, ArrowDown)")
        .param("ref", ParamType::String, false, "Optional target @eN ref")
        .param("selector", ParamType::String, false, "Optional CSS selector")
        .param("role", ParamType::String, false, "Optional ARIA role")
        .param("expanded", ParamType::Boolean, false, "Match the declared aria-expanded state for a role")
        .param("name", ParamType::String, false, "Optional accessible name")
        .availability(ActionAvailability::Shipped)
        .build(),
        SpecBuilder::new(
            "page.origin",
            ActionDomain::Tab,
            "Read only a tab's redacted origin (scheme://host[:port]) and Private Step status without taking a DOM snapshot",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .availability(ActionAvailability::Shipped)
        .example("omasium-ctl call page.origin --tab <tab_id> --json")
        .build(),
        SpecBuilder::new(
            "page.wait",
            ActionDomain::Tab,
            "Wait for a live element, visible text, URL pattern, or redacted origin predicate on a tab",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .param("selector", ParamType::String, false, "CSS selector to wait for")
        .param("text", ParamType::String, false, "Visible text substring to wait for")
        .param("role", ParamType::String, false, "ARIA role to wait for")
        .param("expanded", ParamType::Boolean, false, "Match the declared aria-expanded state for a role")
        .param("name", ParamType::String, false, "Accessible name to wait for")
        .param("url", ParamType::String, false, "URL glob or substring to wait for (timeouts report redacted origin/route only)")
        .param("origin", ParamType::String, false, "Redacted origin (scheme://host[:port]) to wait for without taking a DOM snapshot")
        .param("origin_not", ParamType::String, false, "Redacted origin (scheme://host[:port]) to wait to leave (e.g. after IdP sign-in) without taking a DOM snapshot")
        .param("timeout_ms", ParamType::Integer, false, "Wait timeout in milliseconds")
        .availability(ActionAvailability::Shipped)
        .build(),
        SpecBuilder::new(
            "page.eval",
            ActionDomain::Tab,
            "Evaluate a bounded owner-only JavaScript expression on a live tab via internal CDP",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab])
        .param("expression", ParamType::String, true, "JavaScript expression to evaluate")
        .availability(ActionAvailability::Shipped)
        .build(),
        SpecBuilder::new(
            "workflow.run",
            ActionDomain::Tab,
            "Run a sandboxed Lua 5.4 Playwright-style automation workflow against live visible tabs",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab, TargetKind::Browser])
        .param("script", ParamType::String, false, "Inline Lua 5.4 workflow source")
        .param("workflow", ParamType::String, false, "Discovered workflow name under ~/.config/omasium/workflows/")
        .param("timeout_ms", ParamType::Integer, false, "Wall-clock workflow deadline in milliseconds")
        .availability(ActionAvailability::Shipped)
        .example("omasium-ctl run workflow.lua --focused --json")
        .build(),
        // Reading List
        SpecBuilder::new(
            "reading_list.save",
            ActionDomain::Reader,
            "Save a tab as plain-text Markdown with YAML frontmatter to the local Reading List",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab])
        .shortcut("Ctrl+Shift+D")
        .private_policy(PrivateWindowPolicy::ConfirmOnPrivateWrite)
        .availability(ActionAvailability::Planned)
        .events(&["reading_list.saved"])
        .build(),
        SpecBuilder::new(
            "reading_list.list",
            ActionDomain::Reader,
            "List saved Reading List items",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .param(
            "status",
            ParamType::String,
            false,
            "unread | reading | archived",
        )
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "reading_list.search",
            ActionDomain::Reader,
            "Full-text search across Reading List items via SQLite FTS5",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .param("query", ParamType::String, true, "FTS5 search query")
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "reading_list.status",
            ActionDomain::Reader,
            "Update a Reading List item's status (unread, reading, archived)",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::ReadingItem])
        .param(
            "status",
            ParamType::String,
            true,
            "unread | reading | archived",
        )
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "reading_list.open",
            ActionDomain::Reader,
            "Open the Reading List or a specific saved article in Reader Mode",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser, TargetKind::ReadingItem])
        .shortcut("Ctrl+Shift+L")
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "reading_list.delete",
            ActionDomain::Reader,
            "Soft-delete a Reading List item",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::ReadingItem])
        .availability(ActionAvailability::Planned)
        .build(),
        // Saved Bookmarks
        SpecBuilder::new(
            "bookmark.add",
            ActionDomain::Bookmark,
            "Save a URL or tab into flat searchable Saved bookmarks",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Tab, TargetKind::Browser])
        .shortcut("Ctrl+D")
        .param(
            "url",
            ParamType::String,
            false,
            "URL to save (defaults to tab URL)",
        )
        .param("title", ParamType::String, false, "Bookmark title")
        .param(
            "path",
            ParamType::String,
            false,
            "Optional flattened path tags (e.g. dev/wayland)",
        )
        .availability(ActionAvailability::Planned)
        .events(&["bookmark.added"])
        .example("omasium bookmark add --tab t12 --path dev/wayland")
        .build(),
        SpecBuilder::new(
            "bookmark.remove",
            ActionDomain::Bookmark,
            "Soft-delete a Saved bookmark",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Bookmark])
        .availability(ActionAvailability::Planned)
        .events(&["bookmark.removed"])
        .build(),
        SpecBuilder::new(
            "bookmark.list",
            ActionDomain::Bookmark,
            "List or search Saved bookmarks",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Browser])
        .param("query", ParamType::String, false, "Optional search filter")
        .availability(ActionAvailability::Planned)
        .example("omasium bookmark list --query hyprland --json")
        .build(),
        SpecBuilder::new(
            "bookmark.import",
            ActionDomain::Bookmark,
            "Import standard HTML bookmarks into Omasium folders and Saved bookmarks",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .param("path", ParamType::String, true, "Path to bookmarks.html")
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "bookmark.export",
            ActionDomain::Bookmark,
            "Export Omasium folders, pins, and Saved bookmarks to standard HTML",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .param(
            "out",
            ParamType::String,
            true,
            "Destination bookmarks.html path",
        )
        .availability(ActionAvailability::Planned)
        .build(),
        // Owner-only Notes (strictly forbidden to external clients & OrganizeGrant)
        SpecBuilder::new(
            "note.path",
            ActionDomain::Note,
            "Resolve the owner-only Markdown file path for a page or workspace note",
            AuthorityRequirement::OwnerOnly,
        )
        .desc("Strictly owner-only; external clients and OrganizeGrant always receive Denied.")
        .targets(&[TargetKind::Tab, TargetKind::Pin, TargetKind::Workspace])
        .private_policy(PrivateWindowPolicy::ConfirmOnPrivateWrite)
        .availability(ActionAvailability::Planned)
        .example("omasium note path --tab t12")
        .build(),
        SpecBuilder::new(
            "note.read",
            ActionDomain::Note,
            "Read an owner-only page or workspace Markdown note",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Note, TargetKind::Tab, TargetKind::Workspace])
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "note.write",
            ActionDomain::Note,
            "Write or replace an owner-only page or workspace Markdown note",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Note, TargetKind::Tab, TargetKind::Workspace])
        .private_policy(PrivateWindowPolicy::ConfirmOnPrivateWrite)
        .param("text", ParamType::String, true, "Markdown content")
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "note.append",
            ActionDomain::Note,
            "Append Markdown text or a page quote to an owner-only note",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab, TargetKind::Pin, TargetKind::Workspace])
        .private_policy(PrivateWindowPolicy::ConfirmOnPrivateWrite)
        .param("text", ParamType::String, true, "Markdown text to append")
        .availability(ActionAvailability::Planned)
        .example("omasium note append --tab t12 --text '- check EDID serial fallback'")
        .build(),
        SpecBuilder::new(
            "note.open",
            ActionDomain::Note,
            "Open the Right Panel Note editor or external $EDITOR for a page/workspace note",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab, TargetKind::Workspace])
        .shortcut("Ctrl+Alt+N")
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "note.search",
            ActionDomain::Note,
            "Search owner-only notes via SQLite FTS5",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .param("query", ParamType::String, true, "FTS5 search query")
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "note.delete",
            ActionDomain::Note,
            "Soft-delete an owner-only note metadata record",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Note])
        .availability(ActionAvailability::Planned)
        .build(),
    ]
}

fn register_shield_actions() -> Vec<ActionSpec> {
    vec![
        SpecBuilder::new(
            "shield.status",
            ActionDomain::Shield,
            "Inspect native Rust Shield posture and blocked counts for a tab or host",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab, TargetKind::Host, TargetKind::Browser])
        .availability(ActionAvailability::Planned)
        .example("omasium shield status --tab t12 --json")
        .build(),
        SpecBuilder::new(
            "shield.set",
            ActionDomain::Shield,
            "Set per-host Shield posture (off, standard, strict)",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Host])
        .param("host", ParamType::String, true, "Target host")
        .param("mode", ParamType::String, true, "off | standard | strict")
        .availability(ActionAvailability::Planned)
        .events(&["shield.updated"])
        .example("omasium shield set --host bank.example.com --mode off")
        .build(),
        SpecBuilder::new(
            "shield.allow",
            ActionDomain::Shield,
            "Allow a blocked third-party host on a given first-party site",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Host])
        .param("host", ParamType::String, true, "Host to allow")
        .param("on", ParamType::String, true, "First-party host scope")
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "shield.lists_list",
            ActionDomain::Shield,
            "List configured Shield filter lists and update timestamps",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "shield.lists_update",
            ActionDomain::Shield,
            "Trigger privacy-preserving ETag/SHA-256 filter list refresh and atomic engine swap",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .cancellable()
        .availability(ActionAvailability::Planned)
        .events(&["shield.lists_updated"])
        .build(),
        SpecBuilder::new(
            "shield.zap",
            ActionDomain::Shield,
            "Append a cosmetic element-zapper selector to custom-filters.txt",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab])
        .param("selector", ParamType::String, true, "CSS selector to hide")
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "shield.custom_path",
            ActionDomain::Shield,
            "Return the path to the user's Shield custom-filters.txt file",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .availability(ActionAvailability::Planned)
        .build(),
    ]
}

fn register_routing_and_peek_actions() -> Vec<ActionSpec> {
    vec![
        SpecBuilder::new(
            "profile.create",
            ActionDomain::Organization,
            "Create an isolated human profile in a browser window",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Window])
        .param("name", ParamType::String, true, "New profile name")
        .example(r#"omasium-ctl call profile.create --auth-kind owner --args '{"name":"Studio"}'"#)
        .build(),
        SpecBuilder::new(
            "launcher.focus",
            ActionDomain::Window,
            "Activate a current launcher entry by window and tab ID",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab])
        .availability(ActionAvailability::Gated)
        .build(),
        SpecBuilder::new(
            "launcher.list",
            ActionDomain::Window,
            "List eligible ordinary tabs for the opt-in desktop launcher",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .availability(ActionAvailability::Gated)
        .build(),
        SpecBuilder::new(
            "app.open",
            ActionDomain::Routing,
            "Launch or focus a web app in an existing browser profile",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .param("url", ParamType::String, true, "HTTP or HTTPS web app URL")
        .param("app_profile", ParamType::String, false, "Saved profile name, defaults to Main")
        .example("omasium --app=https://docs.rs/")
        .build(),
        SpecBuilder::new(
            "peek.open",
            ActionDomain::Routing,
            "Summon keybind/CLI-only floating Little Omasium (app_id=omasium-peek)",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .shortcut("Super+Alt+B")
        .param("url", ParamType::String, false, "Optional URL to open")
        .events(&["peek.opened"])
        .example("omasium --peek https://docs.rs/")
        .build(),
        SpecBuilder::new(
            "peek.promote",
            ActionDomain::Routing,
            "Zero-reload promote Little Omasium's live page into a full Omasium window",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Window])
        .shortcut("Ctrl+O")
        .events(&["peek.promoted"])
        .build(),
        SpecBuilder::new(
            "peek.close",
            ActionDomain::Routing,
            "Close Little Omasium and return compositor focus",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Window])
        .events(&["peek.closed"])
        .build(),
        SpecBuilder::new(
            "route.test",
            ActionDomain::Routing,
            "Dry-run the 4-stage external link pipeline (unwrap, OAuth guard, routing rules) on a URL",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .param("url", ParamType::String, true, "External URL to evaluate")
        .param("source_app", ParamType::String, false, "Optional Hyprland caller window class")
        .availability(ActionAvailability::Planned)
        .example("omasium route test https://github.com/ginger/api/pull/42 --from slack --json")
        .build(),
        SpecBuilder::new(
            "route.list",
            ActionDomain::Routing,
            "List active declarative site routing rules from config.lua and routing.toml",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "route.add",
            ActionDomain::Routing,
            "Add a host/path site routing rule targeting a workspace or profile",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .param("host", ParamType::String, true, "Exact host or wildcard glob")
        .param("path", ParamType::String, false, "Optional path prefix/glob")
        .param("workspace", ParamType::String, true, "Target workspace name or 'active'")
        .availability(ActionAvailability::Planned)
        .events(&["route.added"])
        .build(),
        SpecBuilder::new(
            "route.remove",
            ActionDomain::Routing,
            "Remove a site routing rule by ID",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::RouteRule])
        .availability(ActionAvailability::Planned)
        .events(&["route.removed"])
        .build(),
    ]
}

fn register_downloads_media_pip_actions() -> Vec<ActionSpec> {
    vec![
        SpecBuilder::new(
            "downloads.list",
            ActionDomain::Downloads,
            "List downloads (Private-window downloads excluded from persistent archive)",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Browser])
        .availability(ActionAvailability::Planned)
        .example("omasium downloads list --json")
        .build(),
        SpecBuilder::new(
            "downloads.save",
            ActionDomain::Downloads,
            "Save a download to an explicit approved destination directory",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab, TargetKind::Download])
        .param(
            "destination",
            ParamType::String,
            true,
            "Explicit approved destination path",
        )
        .cancellable()
        .availability(ActionAvailability::Planned)
        .events(&["download.started", "download.completed"])
        .build(),
        SpecBuilder::new(
            "downloads.copy_path",
            ActionDomain::Downloads,
            "Copy the absolute filesystem path of a download to the clipboard",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Download])
        .param(
            "latest",
            ParamType::Boolean,
            false,
            "Use the most recently completed download",
        )
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "downloads.cancel",
            ActionDomain::Downloads,
            "Cancel an active download and remove partial staging files",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Download])
        .availability(ActionAvailability::Planned)
        .events(&["download.cancelled"])
        .build(),
        SpecBuilder::new(
            "downloads.open",
            ActionDomain::Downloads,
            "Open a completed download in its desktop application (never auto-executes)",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Download])
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "downloads.pause",
            ActionDomain::Downloads,
            "Pause an in-progress download",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Download])
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "downloads.resume",
            ActionDomain::Downloads,
            "Resume a paused download",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Download])
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "downloads.delete",
            ActionDomain::Downloads,
            "Delete a downloaded file from disk and soft-delete its archive record",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Download])
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "archive.downloads",
            ActionDomain::Downloads,
            "Open unified Archive directly at the Downloads scope",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Window])
        .shortcut("Ctrl+J")
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "media.list",
            ActionDomain::Media,
            "List active audible and media tabs",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .availability(ActionAvailability::Planned)
        .example("omasium media list --json")
        .build(),
        SpecBuilder::new(
            "media.mute",
            ActionDomain::Media,
            "Toggle or set audio mute on a tab",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab])
        .shortcut("Alt+Shift+M")
        .param(
            "muted",
            ParamType::Boolean,
            false,
            "Explicit mute state; toggles if omitted",
        )
        .availability(ActionAvailability::Planned)
        .events(&["media.mute_changed"])
        .build(),
        SpecBuilder::new(
            "media.play_pause",
            ActionDomain::Media,
            "Toggle play/pause on an active media tab",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab])
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "pip.toggle",
            ActionDomain::Pip,
            "Move a live tab into or out of a compact floating window",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab])
        .shortcut("Ctrl+Alt+P")
        .events(&["pip.toggled"])
        .build(),
        SpecBuilder::new(
            "pip.close",
            ActionDomain::Pip,
            "Close the floating tab window",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .events(&["pip.closed"])
        .build(),
    ]
}

fn register_memory_actions() -> Vec<ActionSpec> {
    vec![
        SpecBuilder::new(
            "memory.status",
            ActionDomain::Memory,
            "Inspect owner-only browser RAM tiers, protection counts, and host pressure telemetry",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .example("omasium memory --json")
        .build(),
        SpecBuilder::new(
            "memory.workers",
            ActionDomain::Memory,
            "Inspect confined external worker cgroup budgets and live worker sessions",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .example("omasium memory workers --json")
        .build(),
        SpecBuilder::new(
            "memory.freeze",
            ActionDomain::Memory,
            "Request T3 web-lifecycle freeze on an eligible hidden tab (respects protections)",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Tab])
        .capability("supports_web_lifecycle_freeze")
        .events(&["tab.frozen"])
        .build(),
        SpecBuilder::new(
            "memory.hibernate",
            ActionDomain::Memory,
            "Cooperatively hibernate an eligible tab to T4 (CloseBrowser(false), respects protections)",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Tab])
        .capability("supports_cooperative_close")
        .events(&["tab.hibernated"])
        .build(),
        SpecBuilder::new(
            "memory.wake",
            ActionDomain::Memory,
            "Wake a frozen (T3), hibernated (T4), or cold (T5) tab",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Tab])
        .events(&["tab.woken"])
        .build(),
        SpecBuilder::new(
            "memory.keep_awake",
            ActionDomain::Memory,
            "Set or clear the keep_awake protection flag on a tab",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Tab])
        .param("keep_awake", ParamType::Boolean, true, "Enable or disable keep_awake protection")
        .build(),
        SpecBuilder::new(
            "tab.freeze",
            ActionDomain::Memory,
            "Alias for memory.freeze on a target tab",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Tab])
        .capability("supports_web_lifecycle_freeze")
        .build(),
        SpecBuilder::new(
            "tab.hibernate",
            ActionDomain::Memory,
            "Alias for memory.hibernate on a target tab",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Tab])
        .capability("supports_cooperative_close")
        .build(),
        SpecBuilder::new(
            "tab.wake",
            ActionDomain::Memory,
            "Alias for memory.wake on a target tab",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Tab])
        .build(),
        SpecBuilder::new(
            "tab.keep_awake",
            ActionDomain::Memory,
            "Alias for memory.keep_awake on a target tab",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Tab])
        .param("keep_awake", ParamType::Boolean, true, "Enable or disable keep_awake")
        .build(),
        SpecBuilder::new(
            "workspace.hibernate",
            ActionDomain::Memory,
            "Cooperatively hibernate eligible non-protected tabs in a workspace",
            AuthorityRequirement::OwnerOrOrganizeGrant,
        )
        .targets(&[TargetKind::Workspace])
        .capability("supports_cooperative_close")
        .build(),
    ]
}

fn register_auth_and_extension_actions() -> Vec<ActionSpec> {
    vec![
        SpecBuilder::new(
            "ext.list",
            ActionDomain::Extension,
            "List installed extensions for a human profile (strictly owner-only)",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Profile, TargetKind::Browser])
        .availability(ActionAvailability::Planned)
        .example("omasium ext list --profile Main --json")
        .build(),
        SpecBuilder::new(
            "ext.install",
            ActionDomain::Extension,
            "Install and unpack a CRX3 extension into a human profile (strictly owner-only)",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Profile])
        .param("source", ParamType::String, true, "Chrome Web Store ID or local .crx path")
        .availability(ActionAvailability::Planned)
        .events(&["ext.installed"])
        .build(),
        SpecBuilder::new(
            "ext.enable",
            ActionDomain::Extension,
            "Enable an installed extension in a human profile",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Extension, TargetKind::Profile])
        .availability(ActionAvailability::Planned)
        .events(&["ext.enabled"])
        .build(),
        SpecBuilder::new(
            "ext.disable",
            ActionDomain::Extension,
            "Disable an installed extension in a human profile",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Extension, TargetKind::Profile])
        .availability(ActionAvailability::Planned)
        .events(&["ext.disabled"])
        .build(),
        SpecBuilder::new(
            "ext.pin",
            ActionDomain::Extension,
            "Pin an extension icon to one of the max 2 top-bar slots left of right-panel toggle",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Extension])
        .param("slot", ParamType::Integer, false, "Top-bar slot 1 or 2")
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "ext.unpin",
            ActionDomain::Extension,
            "Unpin an extension icon from the top bar back into About/palette",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Extension])
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "ext.update",
            ActionDomain::Extension,
            "Check and stage updates for installed extensions",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser, TargetKind::Extension])
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "ext.remove",
            ActionDomain::Extension,
            "Remove an installed extension and its profile storage",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Extension, TargetKind::Profile])
        .availability(ActionAvailability::Planned)
        .events(&["ext.removed"])
        .build(),
        SpecBuilder::new(
            "setup.vault",
            ActionDomain::Auth,
            "Inspect Linux NativeMessagingHosts, 1Password allowlist, and local vault CLI bridges (strictly owner-only)",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .availability(ActionAvailability::Planned)
        .example("omasium setup vault")
        .build(),
        SpecBuilder::new(
            "auth.passkey_check",
            ActionDomain::Auth,
            "Run Linux WebAuthn/passkey environment diagnostics (hidraw, BlueZ/D-Bus, dual-extension conflict check)",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .availability(ActionAvailability::Planned)
        .example("omasium auth passkey-check --json")
        .build(),
        SpecBuilder::new(
            "auth.passkey_ceremony",
            ActionDomain::Auth,
            "Human-only WebAuthn/FIDO2 passkey registration or sign-in ceremony in trusted chrome",
            AuthorityRequirement::HumanDecisionOnly,
        )
        .targets(&[TargetKind::Tab])
        .availability(ActionAvailability::Gated)
        .build(),
        SpecBuilder::new(
            "auth.vault_autofill",
            ActionDomain::Auth,
            "Human-only exact-origin Vault Picker credential autofill",
            AuthorityRequirement::HumanDecisionOnly,
        )
        .targets(&[TargetKind::Tab])
        .shortcut("Ctrl+Shift+\\")
        .availability(ActionAvailability::Planned)
        .build(),
    ]
}

fn register_sync_and_supervision_actions() -> Vec<ActionSpec> {
    vec![
        SpecBuilder::new(
            "sync.status",
            ActionDomain::Sync,
            "Inspect multi-device sync transport health, cursors, and paired peers",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .availability(ActionAvailability::Shipped)
        .build(),
        SpecBuilder::new(
            "sync.now",
            ActionDomain::Sync,
            "Trigger an immediate sync delta push/pull",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .availability(ActionAvailability::Shipped)
        .build(),
        SpecBuilder::new(
            "sync.export",
            ActionDomain::Sync,
            "Export an encrypted or plain delta sync bundle",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .param("path", ParamType::String, true, "Destination sync bundle file path")
        .param("passphrase", ParamType::String, false, "Optional encryption passphrase")
        .availability(ActionAvailability::Shipped)
        .build(),
        SpecBuilder::new(
            "sync.import",
            ActionDomain::Sync,
            "Import a local sync delta bundle",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Browser])
        .param("path", ParamType::String, true, "Source sync bundle file path")
        .param("passphrase", ParamType::String, false, "Optional decryption passphrase")
        .availability(ActionAvailability::Shipped)
        .build(),
        SpecBuilder::new(
            "sync.send_tab",
            ActionDomain::Sync,
            "Send a clean URL (never cookies or drafts) to a paired device",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab])
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "sync.pull_workspace",
            ActionDomain::Sync,
            "Pull a workspace tab list from a paired device",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Workspace])
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "sync.pair",
            ActionDomain::Sync,
            "Pair a sync peer with mandatory in-chrome 6-word SAS human confirmation",
            AuthorityRequirement::HumanDecisionOnly,
        )
        .targets(&[TargetKind::Browser])
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "sync.unpair",
            ActionDomain::Sync,
            "Unpair a synced device with explicit human confirmation",
            AuthorityRequirement::HumanDecisionOnly,
        )
        .targets(&[TargetKind::Browser])
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "profile.transfer",
            ActionDomain::Sync,
            "One-time user-confirmed encrypted profile bootstrap to a paired devbox",
            AuthorityRequirement::HumanDecisionOnly,
        )
        .targets(&[TargetKind::Profile])
        .availability(ActionAvailability::Planned)
        .build(),
        SpecBuilder::new(
            "supervision.status",
            ActionDomain::Supervision,
            "Check your pending, session or remembered approval and allowed actions. Reuse the same client ID and browser profile",
            AuthorityRequirement::SessionRead,
        )
        .targets(&[TargetKind::Session, TargetKind::Window, TargetKind::Tab])
        .param("wait_ms",ParamType::Integer,false,"Wait up to 60000 ms during approval, takeover or a private step. Returns status only. Refresh the page snapshot before continuing")
        .example("omasium-ctl --json call supervision.status --auth-kind external --client-id my-agent")
        .build(),
        SpecBuilder::new(
            "supervision.request_grant",
            ActionDomain::Supervision,
            "Request human approval for an explicit scoped grant (returns PendingDecision)",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Session, TargetKind::Window, TargetKind::Tab, TargetKind::Workspace])
        .param("scope", ParamType::String, false, "Permission scope: 'browse' (default) or 'organize'")
        .param("requested_action", ParamType::String, false, "Action ID being requested")
        .param("reason", ParamType::String, false, "Human-readable rationale shown in chrome")
        .events(&["decision.pending"])
        .build(),
        SpecBuilder::new(
            "supervision.request_loan",
            ActionDomain::Supervision,
            "Request a human-approved text/region loan from a tab (returns PendingDecision)",
            AuthorityRequirement::OwnerOrApprovedGrant,
        )
        .targets(&[TargetKind::Tab])
        .param("reason", ParamType::String, false, "Human-readable rationale shown in chrome")
        .events(&["decision.pending"])
        .build(),
        SpecBuilder::new(
            "supervision.private_step_enter",
            ActionDomain::Supervision,
            "Enter a Private Step, suspending outside commands, streams, and capture on a tab",
            AuthorityRequirement::OwnerOnly,
        )
        .targets(&[TargetKind::Tab, TargetKind::Session])
        .events(&["private_step.entered"])
        .build(),
        SpecBuilder::new(
            "supervision.private_step_resume",
            ActionDomain::Supervision,
            "Human-only decision to resume or decline external access after a Private Step",
            AuthorityRequirement::HumanDecisionOnly,
        )
        .targets(&[TargetKind::Tab, TargetKind::Session])
        .events(&["private_step.resumed"])
        .build(),
        SpecBuilder::new(
            "supervision.decision_approve",
            ActionDomain::Supervision,
            "Human-only approval of a pending broker decision (external callers cannot self-approve)",
            AuthorityRequirement::HumanDecisionOnly,
        )
        .targets(&[TargetKind::Grant])
        .events(&["decision.resolved"])
        .build(),
        SpecBuilder::new(
            "supervision.decision_deny",
            ActionDomain::Supervision,
            "Human-only denial of a pending broker decision",
            AuthorityRequirement::HumanDecisionOnly,
        )
        .targets(&[TargetKind::Grant])
        .events(&["decision.resolved"])
        .build(),
        SpecBuilder::new(
            "loan.read",
            ActionDomain::Supervision,
            "Read the explicitly loaned text/region snapshot for a Loan caller (no page control)",
            AuthorityRequirement::SessionRead,
        )
        .targets(&[TargetKind::Tab])
        .forbids_external(false)
        .allows_loan()
        .result(json!({ "type": "object", "properties": { "loan_id": { "type": "string" }, "text": { "type": "string" } } }))
        .build(),
    ]
}

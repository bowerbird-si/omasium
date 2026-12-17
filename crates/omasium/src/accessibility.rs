//! Shared accessibility tree state, node identity and reverse-action protocol
//! between the CEF engine helper and the GPUI window.
//!
//! This module has no CEF or GPUI dependencies so tree updates, removals,
//! multi-frame bounds resolution, stale action rejection and recovery resets
//! can be tested deterministically without a display or browser process.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Stable identity of a live web accessibility node.
///
/// Keying by `(document, tree_id, node_id)` guarantees:
/// - Navigation or reload advances `document` and invalidates every prior node.
/// - Subframes (`<iframe>`) keep distinct `tree_id` values so numeric AX node
///   IDs never collide across frames.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct A11yNodeKey {
    pub document: u64,
    pub tree_id: String,
    pub node_id: i32,
}

impl A11yNodeKey {
    pub fn new(document: u64, tree_id: impl Into<String>, node_id: i32) -> Self {
        Self {
            document,
            tree_id: tree_id.into(),
            node_id,
        }
    }
}

/// Axis-aligned rectangle in logical CSS / DIP coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct A11yRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl A11yRect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }

    /// Translate by `(dx, dy)` in logical coordinates.
    pub fn offset(self, dx: f32, dy: f32) -> Self {
        Self {
            x: self.x + dx,
            y: self.y + dy,
            width: self.width,
            height: self.height,
        }
    }

    /// Apply a 4x4 transform matrix (row-major, matching Chromium's
    /// `gfx::Transform` serialization in CEF's `accessibility_util.cc`) to the
    /// rectangle's four corners and return the axis-aligned bounding box.
    pub fn transform_by(self, m: &[f32; 16]) -> Self {
        let corners = [
            (self.x, self.y),
            (self.x + self.width, self.y),
            (self.x, self.y + self.height),
            (self.x + self.width, self.y + self.height),
        ];
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for (px, py) in corners {
            let tx = m[0] * px + m[1] * py + m[3];
            let ty = m[4] * px + m[5] * py + m[7];
            let tw = m[12] * px + m[13] * py + m[15];
            let (nx, ny) = if tw.abs() > 1e-6 && (tw - 1.0).abs() > 1e-6 {
                (tx / tw, ty / tw)
            } else {
                (tx, ty)
            };
            min_x = min_x.min(nx);
            min_y = min_y.min(ny);
            max_x = max_x.max(nx);
            max_y = max_y.max(ny);
        }
        if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
            return self;
        }
        Self {
            x: min_x,
            y: min_y,
            width: (max_x - min_x).max(0.0),
            height: (max_y - min_y).max(0.0),
        }
    }

    /// Map page-relative logical coordinates to physical window coordinates
    /// `(x0, y0, x1, y1)` using the measured GPUI page geometry snapshot.
    pub fn to_window_physical(self, geometry: PageGeometry) -> [f64; 4] {
        let scale = f64::from(geometry.scale.max(0.01));
        let x0 = (f64::from(geometry.origin_x) + f64::from(self.x)) * scale;
        let y0 = (f64::from(geometry.origin_y) + f64::from(self.y)) * scale;
        let x1 = (f64::from(geometry.origin_x) + f64::from(self.x) + f64::from(self.width)) * scale;
        let y1 =
            (f64::from(geometry.origin_y) + f64::from(self.y) + f64::from(self.height)) * scale;
        [x0, y0, x1.max(x0), y1.max(y0)]
    }
}

/// Measured page geometry snapshot shared with accessibility bounds translation.
///
/// Mirrors the Phase 2.2 geometry contract: logical origin and size measured by
/// GPUI layout, output scale factor, and a monotonic revision.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageGeometry {
    pub origin_x: f32,
    pub origin_y: f32,
    pub width: f32,
    pub height: f32,
    pub scale: f32,
    pub revision: u64,
}

impl Default for PageGeometry {
    fn default() -> Self {
        Self {
            origin_x: 0.0,
            origin_y: 0.0,
            width: 0.0,
            height: 0.0,
            scale: 1.0,
            revision: 0,
        }
    }
}

/// Semantic web accessibility roles mapped from Chromium AXRole strings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum A11yRole {
    RootWebArea,
    Document,
    GenericContainer,
    Group,
    Main,
    Banner,
    ContentInfo,
    Navigation,
    Article,
    Section,
    Region,
    Complementary,
    Form,
    Heading,
    Paragraph,
    StaticText,
    InlineTextBox,
    Link,
    Button,
    TextField,
    MultilineTextField,
    SearchBox,
    CheckBox,
    RadioButton,
    ComboBox,
    List,
    ListItem,
    LabelText,
    Status,
    Dialog,
    AlertDialog,
    Image,
    Figure,
    Iframe,
    Unknown(String),
}

impl A11yRole {
    pub fn from_cef_role(raw: &str, multiline: bool) -> Self {
        let normalized = raw.strip_prefix('k').unwrap_or(raw);
        match normalized.to_ascii_lowercase().as_str() {
            "rootwebarea" | "webarea" => Self::RootWebArea,
            "document" => Self::Document,
            "genericcontainer" | "none" | "layouttable" | "layouttablecell" | "layouttablerow" => {
                Self::GenericContainer
            }
            "group" => Self::Group,
            "main" => Self::Main,
            "banner" | "header" => Self::Banner,
            "contentinfo" | "footer" => Self::ContentInfo,
            "navigation" => Self::Navigation,
            "article" => Self::Article,
            "section" | "sectionwithoutname" => Self::Section,
            "region" => Self::Region,
            "complementary" => Self::Complementary,
            "form" => Self::Form,
            "heading" => Self::Heading,
            "paragraph" => Self::Paragraph,
            "statictext" => Self::StaticText,
            "inlinetextbox" => Self::InlineTextBox,
            "link" => Self::Link,
            "button" | "togglebutton" | "popupbutton" => Self::Button,
            "textfield" => {
                if multiline {
                    Self::MultilineTextField
                } else {
                    Self::TextField
                }
            }
            "textarea" => Self::MultilineTextField,
            "searchbox" => Self::SearchBox,
            "checkbox" | "switch" => Self::CheckBox,
            "radiobutton" => Self::RadioButton,
            "textfieldwithcombobox" | "comboboxgrouping" | "comboboxselect" => Self::ComboBox,
            "list" => Self::List,
            "listitem" => Self::ListItem,
            "labeltext" => Self::LabelText,
            "status" | "alert" | "log" => Self::Status,
            "dialog" => Self::Dialog,
            "alertdialog" => Self::AlertDialog,
            "image" | "svgroot" | "graphicsdocument" | "graphicsobject" | "graphicssymbol" => {
                Self::Image
            }
            "figure" | "figcaption" => Self::Figure,
            "iframe" | "iframepresentational" => Self::Iframe,
            _ => Self::Unknown(raw.to_owned()),
        }
    }

    pub fn is_editable_role(&self) -> bool {
        matches!(
            self,
            Self::TextField | Self::MultilineTextField | Self::SearchBox | Self::ComboBox
        )
    }

    pub fn is_clickable_role(&self) -> bool {
        matches!(
            self,
            Self::Link
                | Self::Button
                | Self::CheckBox
                | Self::RadioButton
                | Self::TextField
                | Self::MultilineTextField
                | Self::SearchBox
                | Self::ComboBox
        )
    }
}

/// Supported reverse accessibility action kinds advertised on a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum A11yActionKind {
    Focus,
    Activate,
    ScrollIntoView,
    SetValue,
}

/// Reverse accessibility action sent from GPUI to the CEF helper.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum A11yAction {
    Focus,
    Activate,
    ScrollIntoView,
    SetValue(String),
}

impl A11yAction {
    pub fn kind(&self) -> A11yActionKind {
        match self {
            Self::Focus => A11yActionKind::Focus,
            Self::Activate => A11yActionKind::Activate,
            Self::ScrollIntoView => A11yActionKind::ScrollIntoView,
            Self::SetValue(_) => A11yActionKind::SetValue,
        }
    }
}

/// Request from GPUI (or a test harness) to perform an accessibility action on
/// a specific live web node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct A11yActionRequest {
    pub request_id: u64,
    pub target: A11yNodeKey,
    pub action: A11yAction,
}

/// Explicit outcome for a reverse accessibility action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum A11yActionStatus {
    Applied,
    StaleDocument { active_document: u64 },
    StaleNode,
    Unsupported(String),
    Failed(String),
}

/// Result reported back by the CEF helper after attempting an accessibility action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct A11yActionOutcome {
    pub request_id: u64,
    pub target: A11yNodeKey,
    pub status: A11yActionStatus,
}

/// One node in a CEF accessibility tree update.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct A11yNodeData {
    pub id: i32,
    pub role: A11yRole,
    pub name: Option<String>,
    pub value: Option<String>,
    pub description: Option<String>,
    pub placeholder: Option<String>,
    pub url: Option<String>,
    pub html_tag: Option<String>,
    pub dom_node_id: Option<i32>,
    pub child_ids: Vec<i32>,
    pub child_tree_id: Option<String>,
    pub offset_container_id: Option<i32>,
    pub bounds: A11yRect,
    pub transform: Option<[f32; 16]>,
    pub scroll_x: f32,
    pub scroll_y: f32,
    pub focusable: bool,
    pub editable: bool,
    pub multiline: bool,
    pub disabled: bool,
    pub required: bool,
    pub offscreen: bool,
    pub ignored: bool,
    pub checked: Option<bool>,
    pub heading_level: Option<u32>,
    pub live: Option<String>,
}

impl A11yNodeData {
    pub fn supported_actions(&self) -> Vec<A11yActionKind> {
        if self.ignored || self.disabled {
            return Vec::new();
        }
        let mut actions = Vec::new();
        if self.focusable || self.editable || self.role.is_editable_role() {
            actions.push(A11yActionKind::Focus);
        }
        if self.role.is_clickable_role() {
            actions.push(A11yActionKind::Activate);
        }
        if self.focusable || self.role.is_clickable_role() || self.role == A11yRole::Heading {
            actions.push(A11yActionKind::ScrollIntoView);
        }
        if self.editable || self.role.is_editable_role() {
            actions.push(A11yActionKind::SetValue);
        }
        actions
    }
}

/// Incremental accessibility tree update from CEF's `OnAccessibilityTreeChange`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct A11yTreeDelta {
    pub tree_id: String,
    pub parent_tree_id: Option<String>,
    pub focused_tree_id: Option<String>,
    pub root_id: Option<i32>,
    pub focus_id: Option<i32>,
    pub node_id_to_clear: Option<i32>,
    pub has_tree_data: bool,
    pub title: Option<String>,
    pub url: Option<String>,
    pub nodes: Vec<A11yNodeData>,
}

/// Incremental bounds update from CEF's `OnAccessibilityLocationChange`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct A11yLocationChange {
    pub tree_id: String,
    pub node_id: i32,
    pub offset_container_id: Option<i32>,
    pub bounds: A11yRect,
    pub transform: Option<[f32; 16]>,
}

/// Per-frame accessibility tree stored inside [`A11yDocumentState`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct A11yFrameTree {
    pub tree_id: String,
    pub parent_tree_id: Option<String>,
    pub root_id: Option<i32>,
    pub focus_id: Option<i32>,
    pub title: Option<String>,
    pub url: Option<String>,
    pub nodes: BTreeMap<i32, A11yNodeData>,
}

impl A11yFrameTree {
    fn new(tree_id: String) -> Self {
        Self {
            tree_id,
            ..Default::default()
        }
    }

    fn clear_subtree(&mut self, start_id: i32) -> bool {
        let mut stack = vec![start_id];
        let mut visited = BTreeSet::new();
        let mut removed = false;
        while let Some(id) = stack.pop() {
            if !visited.insert(id) {
                continue;
            }
            if let Some(node) = self.nodes.remove(&id) {
                removed = true;
                for child_id in node.child_ids {
                    stack.push(child_id);
                }
            }
        }
        if self
            .focus_id
            .is_some_and(|id| !self.nodes.contains_key(&id))
        {
            self.focus_id = None;
        }
        removed
    }

    fn prune_unreachable(&mut self) -> bool {
        let Some(root_id) = self.root_id else {
            return false;
        };
        if !self.nodes.contains_key(&root_id) {
            return false;
        }
        let mut reachable = BTreeSet::new();
        let mut stack = vec![root_id];
        while let Some(id) = stack.pop() {
            if !reachable.insert(id) {
                continue;
            }
            if let Some(node) = self.nodes.get(&id) {
                for &child_id in &node.child_ids {
                    stack.push(child_id);
                }
            }
        }
        let before = self.nodes.len();
        self.nodes.retain(|id, _| reachable.contains(id));
        if self.focus_id.is_some_and(|id| !reachable.contains(&id)) {
            self.focus_id = None;
        }
        self.nodes.len() != before
    }
}

/// Complete accessibility state for the currently committed document.
#[derive(Clone, Debug, Default)]
pub struct A11yDocumentState {
    document: u64,
    main_tree_id: Option<String>,
    focused_tree_id: Option<String>,
    trees: BTreeMap<String, A11yFrameTree>,
    revision: u64,
}

impl A11yDocumentState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn document(&self) -> u64 {
        self.document
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn main_tree_id(&self) -> Option<&str> {
        self.main_tree_id.as_deref()
    }

    pub fn trees(&self) -> &BTreeMap<String, A11yFrameTree> {
        &self.trees
    }

    pub fn is_empty(&self) -> bool {
        self.trees.values().all(|tree| tree.nodes.is_empty())
    }

    pub fn node_count(&self) -> usize {
        self.trees.values().map(|tree| tree.nodes.len()).sum()
    }

    /// Clear all nodes and bind the state to a newly committed document.
    pub fn reset_for_document(&mut self, document: u64) {
        self.document = document;
        self.main_tree_id = None;
        self.focused_tree_id = None;
        self.trees.clear();
        self.revision = self.revision.wrapping_add(1);
    }

    /// Clear all accessibility state (e.g. on renderer exit, helper disconnect,
    /// or closing the browser view).
    pub fn clear(&mut self) {
        let had_data = !self.trees.is_empty()
            || self.document != 0
            || self.main_tree_id.is_some()
            || self.focused_tree_id.is_some();
        self.document = 0;
        self.main_tree_id = None;
        self.focused_tree_id = None;
        self.trees.clear();
        if had_data {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Apply a CEF tree delta if it belongs to the active document.
    ///
    /// Returns `true` if the observable tree state changed.
    pub fn apply_tree_delta(&mut self, document: u64, delta: A11yTreeDelta) -> bool {
        if document == 0 || document != self.document || delta.tree_id.is_empty() {
            return false;
        }

        let tree_id = delta.tree_id.clone();
        let mut changed = false;

        if delta.has_tree_data {
            if let Some(focused_tree) = delta.focused_tree_id.as_ref().filter(|s| !s.is_empty())
                && self.focused_tree_id.as_deref() != Some(focused_tree.as_str())
            {
                self.focused_tree_id = Some(focused_tree.clone());
                changed = true;
            }
            if delta
                .parent_tree_id
                .as_deref()
                .is_none_or(|parent| parent.is_empty())
                && self.main_tree_id.as_deref() != Some(tree_id.as_str())
            {
                self.main_tree_id = Some(tree_id.clone());
                changed = true;
            }
        } else if self.main_tree_id.is_none() {
            self.main_tree_id = Some(tree_id.clone());
            changed = true;
        }

        let tree = self
            .trees
            .entry(tree_id.clone())
            .or_insert_with(|| A11yFrameTree::new(tree_id.clone()));

        if let Some(clear_id) = delta.node_id_to_clear
            && clear_id != 0
            && tree.clear_subtree(clear_id)
        {
            changed = true;
        }

        if delta.has_tree_data {
            let parent = delta.parent_tree_id.filter(|s| !s.is_empty());
            if tree.parent_tree_id != parent {
                tree.parent_tree_id = parent;
                changed = true;
            }
            if delta.focus_id.is_some() && tree.focus_id != delta.focus_id {
                tree.focus_id = delta.focus_id;
                changed = true;
            }
            if delta.title.is_some() && tree.title != delta.title {
                tree.title = delta.title;
                changed = true;
            }
            if delta.url.is_some() && tree.url != delta.url {
                tree.url = delta.url;
                changed = true;
            }
        }

        if let Some(root_id) = delta.root_id
            && root_id != 0
            && tree.root_id != Some(root_id)
        {
            tree.root_id = Some(root_id);
            changed = true;
        }

        for node in delta.nodes {
            let id = node.id;
            match tree.nodes.get(&id) {
                Some(existing) if existing == &node => {}
                _ => {
                    tree.nodes.insert(id, node);
                    changed = true;
                }
            }
        }

        if tree.prune_unreachable() {
            changed = true;
        }

        // Remove any child frame trees no longer referenced by a live iframe node.
        if self.prune_detached_child_trees() {
            changed = true;
        }

        if changed {
            self.revision = self.revision.wrapping_add(1);
        }
        changed
    }

    fn prune_detached_child_trees(&mut self) -> bool {
        let Some(main_id) = self.main_tree_id.clone() else {
            return false;
        };
        if !self.trees.contains_key(&main_id) {
            return false;
        }
        let mut live_trees = BTreeSet::new();
        let mut stack = vec![main_id];
        while let Some(tree_id) = stack.pop() {
            if !live_trees.insert(tree_id.clone()) {
                continue;
            }
            if let Some(tree) = self.trees.get(&tree_id) {
                for node in tree.nodes.values() {
                    if let Some(child_tree_id) = &node.child_tree_id
                        && !child_tree_id.is_empty()
                    {
                        stack.push(child_tree_id.clone());
                    }
                }
            }
        }
        let before = self.trees.len();
        self.trees.retain(|id, _| live_trees.contains(id));
        if self
            .focused_tree_id
            .as_ref()
            .is_some_and(|id| !live_trees.contains(id))
        {
            self.focused_tree_id = self.main_tree_id.clone();
        }
        self.trees.len() != before
    }

    /// Apply incremental bounds changes if they belong to the active document.
    pub fn apply_location_changes(
        &mut self,
        document: u64,
        changes: &[A11yLocationChange],
    ) -> bool {
        if document == 0 || document != self.document {
            return false;
        }
        let mut changed = false;
        for item in changes {
            let Some(tree) = self.trees.get_mut(&item.tree_id) else {
                continue;
            };
            let Some(node) = tree.nodes.get_mut(&item.node_id) else {
                continue;
            };
            if node.bounds != item.bounds
                || node.offset_container_id != item.offset_container_id
                || node.transform != item.transform
            {
                node.bounds = item.bounds;
                node.offset_container_id = item.offset_container_id;
                node.transform = item.transform;
                changed = true;
            }
        }
        if changed {
            self.revision = self.revision.wrapping_add(1);
        }
        changed
    }

    pub fn get(&self, key: &A11yNodeKey) -> Option<&A11yNodeData> {
        if self.document == 0 || key.document != self.document {
            return None;
        }
        self.trees.get(&key.tree_id)?.nodes.get(&key.node_id)
    }

    pub fn contains(&self, key: &A11yNodeKey) -> bool {
        self.get(key).is_some()
    }

    /// Validate that a reverse action target refers to a live node in the
    /// active document.
    pub fn validate_action(&self, target: &A11yNodeKey) -> Result<&A11yNodeData, A11yActionStatus> {
        if self.document == 0 || target.document != self.document {
            return Err(A11yActionStatus::StaleDocument {
                active_document: self.document,
            });
        }
        self.trees
            .get(&target.tree_id)
            .and_then(|tree| tree.nodes.get(&target.node_id))
            .ok_or(A11yActionStatus::StaleNode)
    }

    /// Resolve the active focused node key across frame trees, if present.
    pub fn focused_node_key(&self) -> Option<A11yNodeKey> {
        if self.document == 0 {
            return None;
        }
        let candidate_trees = [
            self.focused_tree_id.as_deref(),
            self.main_tree_id.as_deref(),
        ];
        for tree_id in candidate_trees.into_iter().flatten() {
            if let Some(tree) = self.trees.get(tree_id)
                && let Some(focus_id) = tree.focus_id
                && tree.nodes.contains_key(&focus_id)
            {
                return Some(A11yNodeKey::new(self.document, tree_id, focus_id));
            }
        }
        None
    }

    /// Resolve a node's page-relative logical bounding box by walking its
    /// `offset_container_id` chain and any enclosing parent frame.
    pub fn resolve_bounds(&self, tree_id: &str, node_id: i32) -> A11yRect {
        self.resolve_bounds_depth(tree_id, node_id, 0)
    }

    fn resolve_bounds_depth(&self, tree_id: &str, node_id: i32, depth: usize) -> A11yRect {
        if depth > 16 {
            return A11yRect::default();
        }
        let Some(tree) = self.trees.get(tree_id) else {
            return A11yRect::default();
        };
        let Some(node) = tree.nodes.get(&node_id) else {
            return A11yRect::default();
        };
        let mut rect = node.bounds;
        if let Some(matrix) = &node.transform {
            rect = rect.transform_by(matrix);
        }

        let mut visited = BTreeSet::new();
        visited.insert(node_id);
        // In Chromium AXRelativeBounds, `offset_container_id == -1` (parsed as
        // `None`) means relative to the frame tree's root node.
        let mut container_id = node
            .offset_container_id
            .or_else(|| tree.root_id.filter(|&root| root != node_id));
        while let Some(cid) = container_id {
            if cid < 0 || !visited.insert(cid) {
                break;
            }
            let Some(container) = tree.nodes.get(&cid) else {
                break;
            };
            rect = rect.offset(
                container.bounds.x - container.scroll_x,
                container.bounds.y - container.scroll_y,
            );
            if let Some(matrix) = &container.transform {
                rect = rect.transform_by(matrix);
            }
            container_id = container
                .offset_container_id
                .or_else(|| tree.root_id.filter(|&root| root != cid));
        }

        if let Some(parent_tree_id) = &tree.parent_tree_id
            && let Some(parent_tree) = self.trees.get(parent_tree_id)
            && let Some((&host_id, _)) = parent_tree
                .nodes
                .iter()
                .find(|(_, candidate)| candidate.child_tree_id.as_deref() == Some(tree_id))
        {
            let host_bounds = self.resolve_bounds_depth(parent_tree_id, host_id, depth + 1);
            rect = rect.offset(host_bounds.x, host_bounds.y);
        }

        rect
    }

    /// Return all live nodes in tree-traversal order starting from the main tree root.
    pub fn iter_nodes(&self) -> Vec<(A11yNodeKey, &A11yNodeData)> {
        let mut out = Vec::new();
        let Some(main_id) = self.main_tree_id.as_deref() else {
            return out;
        };
        let mut visited_trees = BTreeSet::new();
        self.collect_tree_nodes(main_id, &mut visited_trees, &mut out);
        out
    }

    fn collect_tree_nodes<'a>(
        &'a self,
        tree_id: &str,
        visited_trees: &mut BTreeSet<String>,
        out: &mut Vec<(A11yNodeKey, &'a A11yNodeData)>,
    ) {
        if !visited_trees.insert(tree_id.to_owned()) {
            return;
        }
        let Some(tree) = self.trees.get(tree_id) else {
            return;
        };
        let Some(root_id) = tree.root_id else {
            return;
        };
        let mut visited_nodes = BTreeSet::new();
        self.collect_subtree(tree, root_id, &mut visited_nodes, visited_trees, out);
    }

    fn collect_subtree<'a>(
        &'a self,
        tree: &'a A11yFrameTree,
        node_id: i32,
        visited_nodes: &mut BTreeSet<i32>,
        visited_trees: &mut BTreeSet<String>,
        out: &mut Vec<(A11yNodeKey, &'a A11yNodeData)>,
    ) {
        if !visited_nodes.insert(node_id) {
            return;
        }
        let Some(node) = tree.nodes.get(&node_id) else {
            return;
        };
        out.push((
            A11yNodeKey::new(self.document, &tree.tree_id, node_id),
            node,
        ));
        if let Some(child_tree_id) = &node.child_tree_id {
            self.collect_tree_nodes(child_tree_id, visited_trees, out);
        }
        for &child_id in &node.child_ids {
            self.collect_subtree(tree, child_id, visited_nodes, visited_trees, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: i32, role: A11yRole, name: Option<&str>, child_ids: Vec<i32>) -> A11yNodeData {
        A11yNodeData {
            id,
            role,
            name: name.map(str::to_owned),
            value: None,
            description: None,
            placeholder: None,
            url: None,
            html_tag: None,
            dom_node_id: Some(100 + id),
            child_ids,
            child_tree_id: None,
            offset_container_id: None,
            bounds: A11yRect::new(0.0, 0.0, 100.0, 24.0),
            transform: None,
            scroll_x: 0.0,
            scroll_y: 0.0,
            focusable: false,
            editable: false,
            multiline: false,
            disabled: false,
            required: false,
            offscreen: false,
            ignored: false,
            checked: None,
            heading_level: None,
            live: None,
        }
    }

    #[test]
    fn tree_updates_removals_bounds_and_stale_action_rejection() {
        let mut state = A11yDocumentState::new();
        state.reset_for_document(1);

        let mut heading = node(2, A11yRole::Heading, Some("Write a note"), vec![]);
        heading.bounds = A11yRect::new(10.0, 20.0, 200.0, 32.0);
        heading.offset_container_id = Some(1);

        let mut input = node(3, A11yRole::TextField, Some("Heading"), vec![]);
        input.focusable = true;
        input.editable = true;
        input.bounds = A11yRect::new(10.0, 70.0, 300.0, 36.0);
        input.offset_container_id = Some(1);

        let mut root = node(1, A11yRole::RootWebArea, Some("Write a note"), vec![2, 3]);
        root.bounds = A11yRect::new(0.0, 10.0, 800.0, 600.0);

        let delta = A11yTreeDelta {
            tree_id: "main".into(),
            parent_tree_id: None,
            focused_tree_id: Some("main".into()),
            root_id: Some(1),
            focus_id: Some(3),
            node_id_to_clear: None,
            has_tree_data: true,
            title: Some("Write a note".into()),
            url: Some("omasium://draft/".into()),
            nodes: vec![root.clone(), heading, input],
        };

        assert!(state.apply_tree_delta(1, delta.clone()));
        let rev1 = state.revision();
        // Applying an identical update must not bump revision (avoids duplicate announcements).
        assert!(!state.apply_tree_delta(1, delta));
        assert_eq!(state.revision(), rev1);

        // Stale document updates are ignored.
        assert!(!state.apply_tree_delta(
            2,
            A11yTreeDelta {
                tree_id: "main".into(),
                ..Default::default()
            }
        ));

        // Bounds resolution combines node offset with container offset.
        assert_eq!(
            state.resolve_bounds("main", 3),
            A11yRect::new(10.0, 80.0, 300.0, 36.0)
        );
        // Scale and page origin translation match Phase 2.2 geometry.
        let geom = PageGeometry {
            origin_x: 24.0,
            origin_y: 42.0,
            width: 800.0,
            height: 600.0,
            scale: 2.0,
            revision: 1,
        };
        assert_eq!(
            state.resolve_bounds("main", 3).to_window_physical(geom),
            [68.0, 244.0, 668.0, 316.0]
        );

        // Location change updates bounds without rewriting the whole tree.
        assert!(state.apply_location_changes(
            1,
            &[A11yLocationChange {
                tree_id: "main".into(),
                node_id: 3,
                offset_container_id: Some(1),
                bounds: A11yRect::new(10.0, 120.0, 300.0, 36.0),
                transform: None,
            }]
        ));
        assert_eq!(
            state.resolve_bounds("main", 3),
            A11yRect::new(10.0, 130.0, 300.0, 36.0)
        );

        // Focus points to the live input node.
        let input_key = A11yNodeKey::new(1, "main", 3);
        assert_eq!(state.focused_node_key(), Some(input_key.clone()));
        assert!(state.validate_action(&input_key).is_ok());

        // Removing the input from root's children prunes it and rejects stale actions.
        let mut updated_root = root;
        updated_root.child_ids = vec![2];
        assert!(state.apply_tree_delta(
            1,
            A11yTreeDelta {
                tree_id: "main".into(),
                nodes: vec![updated_root],
                ..Default::default()
            }
        ));
        assert_eq!(
            state.validate_action(&input_key),
            Err(A11yActionStatus::StaleNode)
        );
        assert_eq!(state.focused_node_key(), None);

        // Advancing to a new document rejects every key from document 1.
        state.reset_for_document(2);
        assert!(state.is_empty());
        assert_eq!(
            state.validate_action(&A11yNodeKey::new(1, "main", 2)),
            Err(A11yActionStatus::StaleDocument { active_document: 2 })
        );
    }

    #[test]
    fn child_frame_identity_and_nested_bounds() {
        let mut state = A11yDocumentState::new();
        state.reset_for_document(1);

        let mut iframe = node(5, A11yRole::Iframe, Some("Embedded"), vec![]);
        iframe.bounds = A11yRect::new(40.0, 60.0, 300.0, 200.0);
        iframe.child_tree_id = Some("child-frame".into());
        let main_root = node(1, A11yRole::RootWebArea, Some("Host"), vec![5]);

        state.apply_tree_delta(
            1,
            A11yTreeDelta {
                tree_id: "main".into(),
                root_id: Some(1),
                has_tree_data: true,
                nodes: vec![main_root, iframe],
                ..Default::default()
            },
        );

        // Child frame reuses numeric node ID 5 without colliding with main frame node 5.
        let mut child_btn = node(5, A11yRole::Button, Some("Inner Submit"), vec![]);
        child_btn.focusable = true;
        child_btn.bounds = A11yRect::new(12.0, 18.0, 80.0, 28.0);
        let child_root = node(1, A11yRole::RootWebArea, Some("Child"), vec![5]);

        state.apply_tree_delta(
            1,
            A11yTreeDelta {
                tree_id: "child-frame".into(),
                parent_tree_id: Some("main".into()),
                focused_tree_id: Some("child-frame".into()),
                root_id: Some(1),
                focus_id: Some(5),
                has_tree_data: true,
                nodes: vec![child_root, child_btn],
                ..Default::default()
            },
        );

        let main_key = A11yNodeKey::new(1, "main", 5);
        let child_key = A11yNodeKey::new(1, "child-frame", 5);
        assert_ne!(main_key, child_key);
        assert_eq!(state.get(&main_key).unwrap().role, A11yRole::Iframe);
        assert_eq!(state.get(&child_key).unwrap().role, A11yRole::Button);
        assert_eq!(state.focused_node_key(), Some(child_key));
        assert_eq!(
            state.resolve_bounds("child-frame", 5),
            A11yRect::new(52.0, 78.0, 80.0, 28.0)
        );
    }
}

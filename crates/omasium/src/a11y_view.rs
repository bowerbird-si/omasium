//! GPUI AccessKit subtree bridge and browser-owned dialog focus control for
//! Phase 2.7.
//!
//! Converts the active document's [`A11yDocumentState`] into GPUI synthetic
//! AccessKit nodes beneath the measured page rectangle, routes reverse
//! AccessKit actions (`Focus`, `Click`, `ScrollIntoView`, `SetValue`) back to
//! the CEF helper keyed by `(document, tree_id, node_id)`, and coordinates
//! focus suspension/recovery with a browser-owned modal dialog.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use gpui::accesskit::{Action, ActionData, Live, Node, NodeId, Rect, Role, Toggled};
use gpui::{A11ySubtreeBuilder, App, Bounds, Pixels, Window};
use omasium::Control;
use omasium::accessibility::{
    A11yAction, A11yActionKind, A11yActionOutcome, A11yActionRequest, A11yActionStatus,
    A11yDocumentState, A11yFrameTree, A11yLocationChange, A11yNodeData, A11yNodeKey, A11yRole,
    A11yTreeDelta, PageGeometry,
};

/// Mapping from a live GPUI AccessKit synthetic node ID back to its active web
/// node identity and supported reverse actions for the current frame.
#[derive(Clone, Debug)]
pub(crate) struct SyntheticBinding {
    node_id: NodeId,
    key: A11yNodeKey,
    actions: Vec<A11yActionKind>,
}

/// Per-tab accessibility state held inside `web::Live`.
pub(crate) struct PageA11yBridge {
    state: A11yDocumentState,
    geometry: Rc<Cell<PageGeometry>>,
    cef_enabled: bool,
    force_enable: bool,
    next_request_id: u64,
    pending_bindings: Rc<RefCell<Vec<SyntheticBinding>>>,
}

impl PageA11yBridge {
    pub fn new() -> Self {
        let force_enable =
            std::env::var_os("OMASIUM_FORCE_A11Y").is_some_and(|v| !v.is_empty() && v != "0");
        Self {
            state: A11yDocumentState::new(),
            geometry: Rc::new(Cell::new(PageGeometry::default())),
            cef_enabled: false,
            force_enable,
            next_request_id: 1,
            pending_bindings: Rc::new(RefCell::new(Vec::new())),
        }
    }

    pub fn document_state(&self) -> &A11yDocumentState {
        &self.state
    }

    #[allow(dead_code)]
    pub fn geometry(&self) -> PageGeometry {
        self.geometry.get()
    }

    pub fn geometry_cell(&self) -> Rc<Cell<PageGeometry>> {
        self.geometry.clone()
    }

    pub fn bindings_cell(&self) -> Rc<RefCell<Vec<SyntheticBinding>>> {
        self.pending_bindings.clone()
    }

    /// Synchronize CEF accessibility activation with GPUI's live activation flag.
    pub fn sync_active(&mut self, window_a11y_active: bool) -> Option<Control> {
        let desired = window_a11y_active || self.force_enable;
        if desired == self.cef_enabled {
            return None;
        }
        self.cef_enabled = desired;
        if !desired {
            let doc = self.state.document();
            self.state.reset_for_document(doc);
            self.pending_bindings.borrow_mut().clear();
        }
        Some(Control::SetAccessibility(desired))
    }

    /// Force re-sending `Control::SetAccessibility(true)` after a helper restart
    /// or navigation recovery if accessibility is currently active.
    pub fn reset_sync_for_new_session(&mut self) {
        self.cef_enabled = false;
        self.clear();
    }

    /// Update the measured page geometry from GPUI's prepaint layout bounds.
    pub fn record_measured_bounds(
        geometry_cell: &Cell<PageGeometry>,
        bounds: Bounds<Pixels>,
        scale: f32,
    ) {
        let current = geometry_cell.get();
        let next_x = f32::from(bounds.origin.x);
        let next_y = f32::from(bounds.origin.y);
        let next_w = f32::from(bounds.size.width);
        let next_h = f32::from(bounds.size.height);
        if (next_x - current.origin_x).abs() > 0.01
            || (next_y - current.origin_y).abs() > 0.01
            || (next_w - current.width).abs() > 0.01
            || (next_h - current.height).abs() > 0.01
            || (scale - current.scale).abs() > 0.001
        {
            geometry_cell.set(PageGeometry {
                origin_x: next_x,
                origin_y: next_y,
                width: next_w,
                height: next_h,
                scale,
                revision: current.revision.wrapping_add(1),
            });
        }
    }

    pub fn on_committed(&mut self, document: u64) {
        self.state.reset_for_document(document);
        self.pending_bindings.borrow_mut().clear();
    }

    pub fn on_tree_delta(&mut self, document: u64, delta: A11yTreeDelta) -> bool {
        self.state.apply_tree_delta(document, delta)
    }

    pub fn on_locations(&mut self, document: u64, changes: &[A11yLocationChange]) -> bool {
        self.state.apply_location_changes(document, changes)
    }

    pub fn on_action_outcome(&mut self, outcome: A11yActionOutcome) {
        if !matches!(outcome.status, A11yActionStatus::Applied) {
            eprintln!(
                "omasium: a11y action {} on doc {} tree {} node {} -> {:?}",
                outcome.request_id,
                outcome.target.document,
                outcome.target.tree_id,
                outcome.target.node_id,
                outcome.status
            );
        }
    }

    /// Clear all live web accessibility nodes on renderer exit, helper
    /// disconnect, browser close, or simulated surface/device loss.
    pub fn clear(&mut self) {
        self.state.clear();
        self.pending_bindings.borrow_mut().clear();
    }

    /// Validate a reverse action against the host's live document state and build
    /// a typed `Control::A11yAction` request if still current.
    pub fn build_action_request(
        &mut self,
        target: A11yNodeKey,
        action: A11yAction,
    ) -> Result<Control, A11yActionStatus> {
        let node = self.state.validate_action(&target)?;
        if node.ignored || node.disabled {
            return Err(A11yActionStatus::Unsupported(
                "target node is disabled or ignored".into(),
            ));
        }
        if matches!(action, A11yAction::SetValue(_))
            && !(node.editable || node.role.is_editable_role())
        {
            return Err(A11yActionStatus::Unsupported(
                "SetValue requires an editable form control".into(),
            ));
        }
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        Ok(Control::A11yAction(A11yActionRequest {
            request_id,
            target,
            action,
        }))
    }

    /// Build a snapshot closure for `div().a11y_synthetic_children(...)`.
    pub fn subtree_builder(
        &self,
        dialog_open: bool,
    ) -> impl FnOnce(&mut A11ySubtreeBuilder) + 'static {
        let state = self.state.clone();
        let geometry_cell = self.geometry_cell();
        let bindings_cell = self.bindings_cell();
        move |builder: &mut A11ySubtreeBuilder| {
            let geometry = geometry_cell.get();
            let bindings = populate_accesskit_subtree(&state, geometry, dialog_open, builder);
            *bindings_cell.borrow_mut() = bindings;
        }
    }

    /// Register per-frame GPUI `Window::on_a11y_action` callbacks for every
    /// synthetic web node emitted in prepaint.
    pub fn register_frame_actions(
        bindings_cell: &Rc<RefCell<Vec<SyntheticBinding>>>,
        window: &mut Window,
        dispatch: impl Fn(A11yNodeKey, A11yAction, &mut Window, &mut App) + Clone + 'static,
    ) {
        let bindings = std::mem::take(&mut *bindings_cell.borrow_mut());
        for binding in bindings {
            for kind in binding.actions {
                let key = binding.key.clone();
                let dispatch = dispatch.clone();
                match kind {
                    A11yActionKind::Focus => {
                        window.on_a11y_action(binding.node_id, Action::Focus, move |_, w, cx| {
                            dispatch(key.clone(), A11yAction::Focus, w, cx);
                        });
                    }
                    A11yActionKind::Activate => {
                        window.on_a11y_action(binding.node_id, Action::Click, move |_, w, cx| {
                            dispatch(key.clone(), A11yAction::Activate, w, cx);
                        });
                    }
                    A11yActionKind::ScrollIntoView => {
                        window.on_a11y_action(
                            binding.node_id,
                            Action::ScrollIntoView,
                            move |_, w, cx| {
                                dispatch(key.clone(), A11yAction::ScrollIntoView, w, cx);
                            },
                        );
                    }
                    A11yActionKind::SetValue => {
                        window.on_a11y_action(
                            binding.node_id,
                            Action::SetValue,
                            move |data, w, cx| {
                                let text = match data {
                                    Some(ActionData::Value(s)) => Some(s.to_string()),
                                    Some(ActionData::NumericValue(n)) => Some(n.to_string()),
                                    _ => None,
                                };
                                if let Some(text) = text {
                                    dispatch(key.clone(), A11yAction::SetValue(text), w, cx);
                                }
                            },
                        );
                    }
                }
            }
        }
    }
}

/// Project [`A11yDocumentState`] into GPUI's `A11ySubtreeBuilder`.
///
/// Every pushed node is assigned a deterministic synthetic [`NodeId`] derived
/// from `(document, tree_id, node_id)`. Intermediate nodes retain their exact
/// child lists while the enclosing `WebView` parent node's children are set to
/// only the top-level document root(s), ensuring a valid single-parent tree.
fn populate_accesskit_subtree(
    state: &A11yDocumentState,
    geometry: PageGeometry,
    dialog_open: bool,
    builder: &mut A11ySubtreeBuilder,
) -> Vec<SyntheticBinding> {
    if state.document() == 0 {
        return Vec::new();
    }
    let Some(main_tree_id) = state.main_tree_id() else {
        return Vec::new();
    };
    let Some(main_tree) = state.trees().get(main_tree_id) else {
        return Vec::new();
    };
    let Some(main_root_id) = main_tree.root_id else {
        return Vec::new();
    };
    if !main_tree.nodes.contains_key(&main_root_id) {
        return Vec::new();
    }

    let existing_parent_children: Vec<NodeId> = builder.parent_node().children().to_vec();

    // First pass: collect reachable projected nodes and their child IDs.
    let mut visited_trees = BTreeSet::new();
    let mut projected_order: Vec<(A11yNodeKey, NodeId)> = Vec::new();
    let mut projected_children: BTreeMap<A11yNodeKey, Vec<NodeId>> = BTreeMap::new();
    let mut key_to_node_id: BTreeMap<A11yNodeKey, NodeId> = BTreeMap::new();

    let root_ids = project_frame_tree(
        state,
        main_tree,
        builder,
        &mut visited_trees,
        &mut projected_order,
        &mut projected_children,
        &mut key_to_node_id,
    );

    if root_ids.is_empty() {
        return Vec::new();
    }

    // Second pass: construct AccessKit nodes and register them in the builder.
    let mut bindings = Vec::new();
    for (key, ak_id) in projected_order {
        let Some(tree) = state.trees().get(&key.tree_id) else {
            continue;
        };
        let Some(data) = tree.nodes.get(&key.node_id) else {
            continue;
        };
        let mut ak_node = build_accesskit_node(state, tree, data, geometry);
        if let Some(children) = projected_children.get(&key)
            && !children.is_empty()
        {
            ak_node.set_children(children.clone());
        }
        let actions = data.supported_actions();
        if builder.push_child(ak_id, ak_node) && !actions.is_empty() {
            bindings.push(SyntheticBinding {
                node_id: ak_id,
                key,
                actions,
            });
        }
    }

    // Replace the flat list appended by `push_child` on `parent_node` with only
    // pre-existing GPUI children plus the top-level CEF root(s).
    let mut direct_children = existing_parent_children;
    direct_children.extend(root_ids);
    builder.parent_node().set_children(direct_children);

    // Expose live DOM focus via AccessKit active_descendant when no browser
    // dialog has suspended page focus.
    if !dialog_open
        && let Some(focused_key) = state.focused_node_key()
        && let Some(&focused_id) = key_to_node_id.get(&focused_key)
    {
        builder.parent_node().set_active_descendant(focused_id);
    }

    bindings
}

fn project_frame_tree(
    state: &A11yDocumentState,
    tree: &A11yFrameTree,
    builder: &A11ySubtreeBuilder,
    visited_trees: &mut BTreeSet<String>,
    order: &mut Vec<(A11yNodeKey, NodeId)>,
    children_map: &mut BTreeMap<A11yNodeKey, Vec<NodeId>>,
    key_to_id: &mut BTreeMap<A11yNodeKey, NodeId>,
) -> Vec<NodeId> {
    if !visited_trees.insert(tree.tree_id.clone()) {
        return Vec::new();
    }
    let Some(root_id) = tree.root_id else {
        return Vec::new();
    };
    let mut visited_nodes = BTreeSet::new();
    project_node(
        state,
        tree,
        root_id,
        true,
        builder,
        &mut visited_nodes,
        visited_trees,
        order,
        children_map,
        key_to_id,
    )
}

#[allow(clippy::too_many_arguments)]
fn project_node(
    state: &A11yDocumentState,
    tree: &A11yFrameTree,
    node_id: i32,
    is_tree_root: bool,
    builder: &A11ySubtreeBuilder,
    visited_nodes: &mut BTreeSet<i32>,
    visited_trees: &mut BTreeSet<String>,
    order: &mut Vec<(A11yNodeKey, NodeId)>,
    children_map: &mut BTreeMap<A11yNodeKey, Vec<NodeId>>,
    key_to_id: &mut BTreeMap<A11yNodeKey, NodeId>,
) -> Vec<NodeId> {
    if !visited_nodes.insert(node_id) {
        return Vec::new();
    }
    let Some(data) = tree.nodes.get(&node_id) else {
        return Vec::new();
    };
    if data.role == A11yRole::InlineTextBox {
        return Vec::new();
    }

    let mut projected_kids = Vec::new();
    if let Some(child_tree_id) = &data.child_tree_id
        && let Some(child_tree) = state.trees().get(child_tree_id)
    {
        projected_kids.extend(project_frame_tree(
            state,
            child_tree,
            builder,
            visited_trees,
            order,
            children_map,
            key_to_id,
        ));
    }
    for &cid in &data.child_ids {
        projected_kids.extend(project_node(
            state,
            tree,
            cid,
            false,
            builder,
            visited_nodes,
            visited_trees,
            order,
            children_map,
            key_to_id,
        ));
    }

    // Splice ignored intermediate wrappers so screen readers see clean semantics.
    if data.ignored && !is_tree_root {
        return projected_kids;
    }

    let key = A11yNodeKey::new(state.document(), &tree.tree_id, node_id);
    let ak_id = builder.synthetic_node_id(&key);
    key_to_id.insert(key.clone(), ak_id);
    children_map.insert(key.clone(), projected_kids);
    order.push((key, ak_id));
    vec![ak_id]
}

fn build_accesskit_node(
    state: &A11yDocumentState,
    tree: &A11yFrameTree,
    data: &A11yNodeData,
    geometry: PageGeometry,
) -> Node {
    let ak_role = map_role(&data.role);
    let mut node = Node::new(ak_role);

    let label = data.name.as_deref().or_else(|| {
        if data.role == A11yRole::RootWebArea {
            tree.title.as_deref()
        } else {
            None
        }
    });
    if ak_role == Role::Label {
        // AccessKit's `Role::Label` derives its AT-SPI name from `value`, not `label`.
        if let Some(text) = data.value.as_deref().or(label) {
            node.set_value(text.to_owned());
        }
    } else {
        if let Some(label) = label {
            node.set_label(label.to_owned());
        }
        if let Some(value) = &data.value {
            node.set_value(value.clone());
        }
    }
    if let Some(description) = &data.description {
        node.set_description(description.clone());
    }
    if let Some(placeholder) = &data.placeholder {
        node.set_placeholder(placeholder.clone());
    }
    if let Some(url) = &data.url {
        node.set_url(url.clone());
    }
    if let Some(level) = data.heading_level
        && data.role == A11yRole::Heading
    {
        node.set_level(level as usize);
    }
    if let Some(checked) = data.checked {
        node.set_toggled(if checked {
            Toggled::True
        } else {
            Toggled::False
        });
    }
    if data.disabled {
        node.set_disabled();
    }
    if let Some(live) = &data.live {
        match live.to_ascii_lowercase().as_str() {
            "polite" => node.set_live(Live::Polite),
            "assertive" => node.set_live(Live::Assertive),
            _ => {}
        }
    }

    let resolved = state.resolve_bounds(&tree.tree_id, data.id);
    let [x0, y0, x1, y1] = resolved.to_window_physical(geometry);
    node.set_bounds(Rect { x0, y0, x1, y1 });

    for action in data.supported_actions() {
        match action {
            A11yActionKind::Focus => node.add_action(Action::Focus),
            A11yActionKind::Activate => node.add_action(Action::Click),
            A11yActionKind::ScrollIntoView => node.add_action(Action::ScrollIntoView),
            A11yActionKind::SetValue => node.add_action(Action::SetValue),
        }
    }

    node
}

pub(crate) fn map_role(role: &A11yRole) -> Role {
    match role {
        A11yRole::RootWebArea => Role::RootWebArea,
        A11yRole::Document => Role::Document,
        A11yRole::GenericContainer => Role::GenericContainer,
        A11yRole::Group => Role::Group,
        A11yRole::Main => Role::Main,
        A11yRole::Banner => Role::Banner,
        A11yRole::ContentInfo => Role::ContentInfo,
        A11yRole::Navigation => Role::Navigation,
        A11yRole::Article => Role::Article,
        A11yRole::Section => Role::Section,
        A11yRole::Region => Role::Region,
        A11yRole::Complementary => Role::Complementary,
        A11yRole::Form => Role::Form,
        A11yRole::Heading => Role::Heading,
        A11yRole::Paragraph => Role::Paragraph,
        A11yRole::StaticText | A11yRole::InlineTextBox => Role::Label,
        A11yRole::Link => Role::Link,
        A11yRole::Button => Role::Button,
        A11yRole::TextField => Role::TextInput,
        A11yRole::MultilineTextField => Role::MultilineTextInput,
        A11yRole::SearchBox => Role::SearchInput,
        A11yRole::CheckBox => Role::CheckBox,
        A11yRole::RadioButton => Role::RadioButton,
        A11yRole::ComboBox => Role::ComboBox,
        A11yRole::List => Role::List,
        A11yRole::ListItem => Role::ListItem,
        A11yRole::LabelText => Role::Label,
        A11yRole::Status => Role::Status,
        A11yRole::Dialog => Role::Dialog,
        A11yRole::AlertDialog => Role::AlertDialog,
        A11yRole::Image => Role::Image,
        A11yRole::Figure => Role::Figure,
        A11yRole::Iframe => Role::Iframe,
        A11yRole::Unknown(_) => Role::GenericContainer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium::accessibility::A11yRect;

    fn sample_delta(document: u64) -> (u64, A11yTreeDelta) {
        let make = |id, role: A11yRole, name: &str, focusable, editable, children| A11yNodeData {
            id,
            heading_level: if role == A11yRole::Heading {
                Some(1)
            } else {
                None
            },
            role,
            name: Some(name.into()),
            value: if editable { Some(String::new()) } else { None },
            description: None,
            placeholder: None,
            url: None,
            html_tag: None,
            dom_node_id: Some(1000 + id),
            child_ids: children,
            child_tree_id: None,
            offset_container_id: if id == 1 { None } else { Some(1) },
            bounds: A11yRect::new(10.0, (id as f32) * 30.0, 200.0, 28.0),
            transform: None,
            scroll_x: 0.0,
            scroll_y: 0.0,
            focusable,
            editable,
            multiline: false,
            disabled: false,
            required: false,
            offscreen: false,
            ignored: false,
            checked: None,
            live: None,
        };

        (
            document,
            A11yTreeDelta {
                tree_id: "main".into(),
                parent_tree_id: None,
                focused_tree_id: Some("main".into()),
                root_id: Some(1),
                focus_id: Some(3),
                node_id_to_clear: None,
                has_tree_data: true,
                title: Some("Write a note".into()),
                url: Some("omasium://draft/".into()),
                nodes: vec![
                    make(
                        1,
                        A11yRole::RootWebArea,
                        "Write a note",
                        false,
                        false,
                        vec![2, 3, 4],
                    ),
                    make(2, A11yRole::Heading, "Write a note", false, false, vec![]),
                    make(3, A11yRole::TextField, "Heading", true, true, vec![]),
                    make(
                        4,
                        A11yRole::Button,
                        "Keep on this page",
                        true,
                        false,
                        vec![],
                    ),
                ],
            },
        )
    }

    #[test]
    fn bridge_builds_valid_actions_rejects_stale_and_clears_on_recovery() {
        let mut bridge = PageA11yBridge::new();
        assert!(matches!(
            bridge.sync_active(true),
            Some(Control::SetAccessibility(true))
        ));
        assert!(bridge.sync_active(true).is_none());

        let (doc, delta) = sample_delta(1);
        bridge.on_committed(doc);
        assert!(bridge.on_tree_delta(doc, delta));
        assert_eq!(bridge.document_state().node_count(), 4);

        let field = A11yNodeKey::new(1, "main", 3);
        let heading = A11yNodeKey::new(1, "main", 2);

        // Supported actions build typed control messages.
        assert!(matches!(
            bridge.build_action_request(field.clone(), A11yAction::Focus),
            Ok(Control::A11yAction(req)) if req.target == field
        ));
        assert!(matches!(
            bridge.build_action_request(field.clone(), A11yAction::SetValue("Note".into())),
            Ok(Control::A11yAction(_))
        ));

        // Unsupported action on non-editable node is rejected explicitly.
        assert!(matches!(
            bridge.build_action_request(heading.clone(), A11yAction::SetValue("x".into())),
            Err(A11yActionStatus::Unsupported(_))
        ));

        // Navigating to document 2 immediately invalidates document 1 nodes.
        bridge.on_committed(2);
        assert_eq!(bridge.document_state().node_count(), 0);
        assert!(matches!(
            bridge.build_action_request(field.clone(), A11yAction::Focus),
            Err(A11yActionStatus::StaleDocument { active_document: 2 })
        ));

        // Simulated renderer exit / disconnect / surface loss clears all nodes.
        let (doc2, delta2) = sample_delta(2);
        assert!(bridge.on_tree_delta(doc2, delta2));
        assert_eq!(bridge.document_state().node_count(), 4);
        bridge.clear();
        assert_eq!(bridge.document_state().node_count(), 0);
        assert!(matches!(
            bridge.build_action_request(A11yNodeKey::new(2, "main", 3), A11yAction::Focus),
            Err(A11yActionStatus::StaleDocument { active_document: 0 })
        ));
    }

    #[test]
    fn accesskit_node_maps_roles_actions_and_scaled_bounds() {
        let mut state = A11yDocumentState::new();
        let (doc, delta) = sample_delta(1);
        state.reset_for_document(doc);
        state.apply_tree_delta(doc, delta);

        let tree = state.trees().get("main").unwrap();
        let field = tree.nodes.get(&3).unwrap();
        let geom = PageGeometry {
            origin_x: 0.0,
            origin_y: 42.0,
            width: 800.0,
            height: 558.0,
            scale: 2.0,
            revision: 1,
        };
        let ak = build_accesskit_node(&state, tree, field, geom);
        assert_eq!(ak.role(), Role::TextInput);
        assert_eq!(ak.label(), Some("Heading"));
        assert!(ak.supports_action(Action::Focus));
        assert!(ak.supports_action(Action::Click));
        assert!(ak.supports_action(Action::SetValue));
        // Root at (10, 30), field offset (10, 90) -> logical (20, 120) + page origin (0, 42) -> (20, 162) * 2 = (40, 324)
        let bounds = ak.bounds().unwrap();
        assert_eq!(bounds.x0, 40.0);
        assert_eq!(bounds.y0, 324.0);
        assert_eq!(bounds.x1, 440.0);
        assert_eq!(bounds.y1, 380.0);

        // StaticText maps to Role::Label with text stored in `value` for AccessKit/AT-SPI.
        let mut static_text = field.clone();
        static_text.id = 99;
        static_text.role = A11yRole::StaticText;
        static_text.name = Some("Kept here · Note".into());
        static_text.value = None;
        let label_ak = build_accesskit_node(&state, tree, &static_text, geom);
        assert_eq!(label_ak.role(), Role::Label);
        assert_eq!(label_ak.value(), Some("Kept here · Note"));
    }
}

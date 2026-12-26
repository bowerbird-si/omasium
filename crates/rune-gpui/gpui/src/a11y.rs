//! AccessKit roles and nodes, in Rune's terms.
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};

use accesskit::{Action, ActionData, Node, NodeId, Role, Toggled};
use rune::{El, Tx, el};

use crate::host::Host;
use crate::*;

fn role_name(role: Role) -> &'static str {
    use Role as R;
    match role {
        R::Button | R::DefaultButton => "button",
        R::Link => "link",
        R::Heading => "heading",
        R::TextInput | R::MultilineTextInput => "textbox",
        R::SearchInput => "searchbox",
        R::CheckBox => "checkbox",
        R::Switch => "switch",
        R::RadioButton => "radio",
        R::ComboBox | R::EditableComboBox => "combobox",
        R::Tab => "tab",
        R::TabList => "tablist",
        R::TabPanel => "tabpanel",
        R::Menu => "menu",
        R::MenuItem => "menuitem",
        R::List => "list",
        R::ListItem => "listitem",
        R::ListBox => "listbox",
        R::ListBoxOption => "option",
        R::Dialog => "dialog",
        R::AlertDialog => "alertdialog",
        R::Status => "status",
        R::Alert => "alert",
        R::Image => "image",
        R::Navigation => "navigation",
        R::Main => "main",
        R::Banner => "banner",
        R::Search => "search",
        R::Form => "form",
        R::Article => "article",
        R::Complementary => "complementary",
        R::ContentInfo => "contentinfo",
        R::Region => "region",
        R::Paragraph => "paragraph",
        R::Label | R::TextRun => "text",
        _ => "group",
    }
}

pub(crate) fn describe(
    mut e: El,
    role: Option<Role>,
    label: Option<&SharedString>,
    clickable: bool,
) -> El {
    match role {
        Some(role) => e = e.role(role_name(role)),
        None if clickable => e = e.role("button"),
        None => {}
    }
    if let Some(label) = label {
        e = e.label(label.to_string());
    }
    e
}

type Slot = (WindowId, NodeId, Action);
type Listener = Box<dyn FnMut(Option<&ActionData>, &mut Window, &mut App)>;
thread_local! {
    static ACTIONS: RefCell<HashMap<Slot, Listener>> = RefCell::default();
}
pub(crate) fn on_action(
    window: WindowId,
    node: NodeId,
    action: Action,
    f: impl FnMut(Option<&ActionData>, &mut Window, &mut App) + 'static,
) {
    ACTIONS.with_borrow_mut(|actions| actions.insert((window, node, action), Box::new(f)));
}

/// Nodes with no element, such as those of a web page.
pub struct A11ySubtreeBuilder {
    parent: Node,
    nodes: BTreeMap<NodeId, Node>,
}
impl A11ySubtreeBuilder {
    pub fn synthetic_node_id(&self, key: impl Hash) -> NodeId {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        NodeId(hasher.finish())
    }
    pub fn push_child(&mut self, id: NodeId, node: Node) -> bool {
        let new = self.nodes.insert(id, node).is_none();
        if new {
            self.parent.push_child(id);
        }
        new
    }
    pub fn parent_node(&mut self) -> &mut Node {
        &mut self.parent
    }
}

/// Begins the key of an element that stands for a node.
const SYNTHETIC: &str = "a11y-";
const ACTED_ON: [(Action, rune::a11y::Action); 2] = [
    (Action::Click, rune::a11y::Action::Click),
    (Action::Focus, rune::a11y::Action::Focus),
];

/// Runs `build`, and puts what it made in the tree under `e` as elements that draw nothing.
/// `has_focus` is whether `e` has the focus, which the nodes may say is on one of them.
pub(crate) fn subtree(
    mut e: El,
    window: WindowId,
    has_focus: bool,
    build: impl FnOnce(&mut A11ySubtreeBuilder),
) -> El {
    let mut builder = A11ySubtreeBuilder {
        parent: Node::new(Role::GenericContainer),
        nodes: BTreeMap::new(),
    };
    build(&mut builder);
    if builder.parent.is_modal() {
        e = e.a11y_modal();
    }
    let focused = builder.parent.active_descendant();
    if has_focus && focused.is_none() {
        e = e.a11y_focused();
    }
    if builder.nodes.is_empty() {
        return e;
    }
    let roots = builder.parent.children().to_vec();
    let mut children = Vec::new();
    for id in roots {
        children.extend(lower(id, window, focused, &mut builder.nodes));
    }
    e.children(children)
}
/// Bounds are the window's, so each node is placed on its own against `e`'s corner and the
/// screen reader gets them from there.
fn lower(
    id: NodeId,
    window: WindowId,
    focused: Option<NodeId>,
    nodes: &mut BTreeMap<NodeId, Node>,
) -> Option<El> {
    // Taken out, so a cycle ends.
    let node = nodes.remove(&id)?;
    // Only a text input takes a value from a screen reader. This one draws nothing.
    let editable = node.supports_action(Action::SetValue);
    let e = if editable {
        let text = rune::TextEdit::new(node.value().unwrap_or_default().to_owned());
        rune::text_input(&text, rune::TextStyle::new(1.0, 400.0)).color(rune::Color::TRANSPARENT)
    } else {
        el()
    };
    let mut e = e
        .key(format!("{SYNTHETIC}{:x}", id.0))
        .role(role_name(node.role()));
    if let Some(b) = node.bounds() {
        e = e
            .absolute(b.x0 as f32, b.y0 as f32)
            .size((b.x1 - b.x0) as f32, (b.y1 - b.y0) as f32);
    }
    if let Some(label) = node.label() {
        e = e.label(label.to_owned());
    }
    if let Some(value) = node.value().filter(|_| !editable) {
        e = e.a11y_value(value.to_owned());
    }
    if let Some(text) = node.description() {
        e = e.description(text.to_owned());
    }
    if let Some(level) = node.level() {
        e = e.level(level as u32);
    }
    match node.toggled() {
        Some(Toggled::Mixed) => e = e.checked_mixed(),
        Some(on) => e = e.checked(on == Toggled::True),
        None => {}
    }
    if node.is_disabled() {
        e = e.disabled(true);
    }
    if focused == Some(id) {
        e = e.a11y_focused();
    }
    let actions: Vec<_> = ACTED_ON
        .iter()
        .filter(|(action, _)| node.supports_action(*action))
        .copied()
        .collect();
    if !actions.is_empty() {
        let theirs: Vec<_> = actions.iter().map(|(_, a)| *a).collect();
        e = e.a11y_actions(&theirs);
    }
    if editable {
        e = e
            .a11y_text_actions(&[rune::a11y::Action::SetValue])
            .on_a11y_text_action(move |h: &mut Host, action, tx: &mut Tx| {
                let rune::a11y::A11yTextAction::SetValue { value } = action else {
                    return false;
                };
                let slot = (window, id, Action::SetValue);
                let data = ActionData::Value(value.into());
                h.event(window, tx, |window, cx| call(slot, Some(&data), window, cx))
                    .unwrap_or(false)
            });
    }
    let children: Vec<El> = node
        .children()
        .iter()
        .filter_map(|child| lower(*child, window, focused, nodes))
        .collect();
    Some(e.children(children))
}

/// Runs the listener for `slot`. Whether there was one.
fn call(slot: Slot, data: Option<&ActionData>, window: &mut Window, cx: &mut App) -> bool {
    let Some(mut f) = ACTIONS.with_borrow_mut(|a| a.remove(&slot)) else {
        return false;
    };
    f(data, window, cx);
    ACTIONS.with_borrow_mut(|a| {
        a.entry(slot).or_insert(f);
    });
    true
}
/// Drops the listeners of the window's last frame.
pub(crate) fn forget(window: WindowId) {
    ACTIONS.with_borrow_mut(|actions| actions.retain(|(w, ..), _| *w != window));
}

/// Does what a screen reader asked of the element with this key.
pub(crate) fn act(
    window: &mut Window,
    key: &str,
    action: rune::a11y::Action,
    cx: &mut App,
) -> bool {
    if let Some(id) = key.strip_prefix(SYNTHETIC) {
        let ours = ACTED_ON.iter().find(|(_, theirs)| *theirs == action);
        let (Some((ours, _)), Ok(id)) = (ours, u64::from_str_radix(id, 16)) else {
            return false;
        };
        return call((window.id(), NodeId(id), *ours), None, window, cx);
    }
    let frame = window.frame.clone();
    let targets = frame.a11y.borrow();
    let Some((node, listener)) = targets.get(key) else {
        return false;
    };
    match (action, listener) {
        (rune::a11y::Action::Click, Some(f)) => f.borrow_mut()(None, window, cx),
        (rune::a11y::Action::Click, None) => window.click(*node, &ClickEvent::default(), cx),
        (rune::a11y::Action::Focus, _) => {
            let focus = frame.nodes.borrow()[*node].focus.clone();
            let Some(focus) = focus else { return false };
            focus.focus(window, cx);
        }
        _ => return false,
    }
    true
}

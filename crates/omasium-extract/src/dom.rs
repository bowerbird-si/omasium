//! Fast arena-backed HTML5 DOM built directly on `html5ever` (`0.27`).
//!
//! Uses dense `Vec<Node>` indexing (`NodeId(usize)`) with zero Rc/RefCell churn
//! during extraction, keeping 500 KiB DOM processing well under the 15 ms budget.

use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::{Attribute, ExpandedName, QualName};
use markup5ever::{local_name, namespace_url, ns};
use std::borrow::Cow;

/// Dense arena index of a DOM node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub usize);

/// Element node payload.
#[derive(Clone, Debug)]
pub struct ElementData {
    pub name: QualName,
    pub tag: String,
    pub attrs: Vec<(String, String)>,
}

/// Kind of DOM node.
#[derive(Clone, Debug)]
pub enum NodeKind {
    Document,
    Doctype,
    Element(ElementData),
    Text(String),
    Comment,
    ProcessingInstruction,
}

/// Arena-allocated DOM node.
#[derive(Clone, Debug)]
pub struct DomNode {
    pub parent: Option<NodeId>,
    pub children: Vec<NodeId>,
    pub kind: NodeKind,
}

/// Arena-backed HTML5 DOM tree.
#[derive(Clone, Debug)]
pub struct Dom {
    pub nodes: Vec<DomNode>,
    pub root: NodeId,
}

impl Dom {
    /// Parses a complete HTML5 document into a dense arena DOM.
    #[must_use]
    pub fn parse_document(html: &str) -> Self {
        let sink = ArenaSink::new();
        let parser = html5ever::parse_document(sink, html5ever::ParseOpts::default());
        parser.one(html)
    }

    /// Parses an HTML fragment (wrapped in `<body>` context) into an arena DOM.
    #[must_use]
    pub fn parse_fragment(html: &str) -> Self {
        Self::parse_fragment_in_context(html, "body")
    }

    /// Parses an HTML fragment inside the specified HTML5 context tag
    /// (e.g. `"tbody"` for `<tr>` selections, `"ul"` for `<li>` selections).
    #[must_use]
    pub fn parse_fragment_in_context(html: &str, context_tag: &str) -> Self {
        let sink = ArenaSink::new();
        let local = match context_tag {
            "tbody" => local_name!("tbody"),
            "ul" => local_name!("ul"),
            "ol" => local_name!("ol"),
            "pre" => local_name!("pre"),
            _ => local_name!("body"),
        };
        let context = QualName::new(None, ns!(html), local);
        let parser =
            html5ever::parse_fragment(sink, html5ever::ParseOpts::default(), context, Vec::new());
        parser.one(html)
    }

    #[must_use]
    pub fn node(&self, id: NodeId) -> &DomNode {
        &self.nodes[id.0]
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    #[must_use]
    pub fn element(&self, id: NodeId) -> Option<&ElementData> {
        match &self.nodes[id.0].kind {
            NodeKind::Element(e) => Some(e),
            _ => None,
        }
    }

    #[must_use]
    pub fn tag(&self, id: NodeId) -> Option<&str> {
        self.element(id).map(|e| e.tag.as_str())
    }

    #[must_use]
    pub fn attr(&self, id: NodeId, name: &str) -> Option<&str> {
        self.element(id).and_then(|e| {
            e.attrs
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        })
    }

    #[must_use]
    pub fn has_attr(&self, id: NodeId, name: &str) -> bool {
        self.attr(id, name).is_some()
    }

    #[must_use]
    pub fn has_class(&self, id: NodeId, class_name: &str) -> bool {
        self.attr(id, "class")
            .is_some_and(|cls| cls.split_whitespace().any(|tok| tok == class_name))
    }

    #[must_use]
    pub fn id_attr(&self, id: NodeId) -> Option<&str> {
        self.attr(id, "id")
    }

    #[must_use]
    pub fn children(&self, id: NodeId) -> &[NodeId] {
        &self.nodes[id.0].children
    }

    #[must_use]
    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.nodes[id.0].parent
    }

    /// Finds the first descendant element matching `tag_name` (ASCII lowercase).
    #[must_use]
    pub fn find_first_tag(&self, start: NodeId, tag_name: &str) -> Option<NodeId> {
        let mut stack = vec![start];
        while let Some(id) = stack.pop() {
            if self.tag(id) == Some(tag_name) {
                return Some(id);
            }
            for &child in self.children(id).iter().rev() {
                stack.push(child);
            }
        }
        None
    }

    /// Returns the `<body>` element if present, otherwise `self.root`.
    #[must_use]
    pub fn body_or_root(&self) -> NodeId {
        self.find_first_tag(self.root, "body").unwrap_or(self.root)
    }

    /// Collects plain text inside `start`, optionally skipping nodes marked in `pruned`.
    #[must_use]
    pub fn text_content(&self, start: NodeId, pruned: Option<&[bool]>) -> String {
        let mut out = String::new();
        self.collect_text(start, pruned, &mut out);
        out
    }

    fn collect_text(&self, id: NodeId, pruned: Option<&[bool]>, out: &mut String) {
        if let Some(p) = pruned
            && p.get(id.0).copied().unwrap_or(false)
        {
            return;
        }
        match &self.nodes[id.0].kind {
            NodeKind::Text(t) => out.push_str(t),
            NodeKind::Element(e) if e.tag == "br" => out.push('\n'),
            NodeKind::Element(_) | NodeKind::Document => {
                for &child in &self.nodes[id.0].children {
                    self.collect_text(child, pruned, out);
                }
            }
            _ => {}
        }
    }

    /// Matches a simple CSS selector (`#id`, `.class`, `tag`, `tag.class`,
    /// `[attr]`, `[attr="val"]`, or comma-separated combinations) for `reader.strip`.
    #[must_use]
    pub fn matches_simple_selector(&self, id: NodeId, selector: &str) -> bool {
        let Some(elem) = self.element(id) else {
            return false;
        };
        for part in selector.split(',') {
            let sel = part.trim();
            if sel.is_empty() {
                continue;
            }
            if matches_single_compound(elem, sel) {
                return true;
            }
        }
        false
    }
}

fn matches_single_compound(elem: &ElementData, sel: &str) -> bool {
    if let Some(id_target) = sel.strip_prefix('#') {
        return elem.attrs.iter().any(|(k, v)| k == "id" && v == id_target);
    }
    if let Some(cls_target) = sel.strip_prefix('.') {
        return elem
            .attrs
            .iter()
            .any(|(k, v)| k == "class" && v.split_whitespace().any(|t| t == cls_target));
    }
    if sel.starts_with('[') && sel.ends_with(']') {
        let inner = &sel[1..sel.len() - 1];
        if let Some((attr, raw_val)) = inner.split_once('=') {
            let val = raw_val.trim().trim_matches('"').trim_matches('\'');
            let attr = attr.trim();
            return elem
                .attrs
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case(attr) && v == val);
        }
        let attr = inner.trim();
        return elem.attrs.iter().any(|(k, _)| k.eq_ignore_ascii_case(attr));
    }
    if let Some((tag_part, cls_part)) = sel.split_once('.') {
        return elem.tag.eq_ignore_ascii_case(tag_part)
            && elem
                .attrs
                .iter()
                .any(|(k, v)| k == "class" && v.split_whitespace().any(|t| t == cls_part));
    }
    if let Some((tag_part, id_part)) = sel.split_once('#') {
        return elem.tag.eq_ignore_ascii_case(tag_part)
            && elem.attrs.iter().any(|(k, v)| k == "id" && v == id_part);
    }
    elem.tag.eq_ignore_ascii_case(sel)
}

// ---------------------------------------------------------------------------
// html5ever TreeSink implementation
// ---------------------------------------------------------------------------

struct ArenaSink {
    nodes: Vec<DomNode>,
    quirks: QuirksMode,
}

impl ArenaSink {
    fn new() -> Self {
        let root = DomNode {
            parent: None,
            children: Vec::new(),
            kind: NodeKind::Document,
        };
        Self {
            nodes: vec![root],
            quirks: QuirksMode::NoQuirks,
        }
    }

    fn alloc(&mut self, kind: NodeKind) -> NodeId {
        let id = NodeId(self.nodes.len());
        self.nodes.push(DomNode {
            parent: None,
            children: Vec::new(),
            kind,
        });
        id
    }

    fn detach_from_parent(&mut self, child: NodeId) {
        if let Some(parent) = self.nodes[child.0].parent.take() {
            self.nodes[parent.0].children.retain(|&c| c != child);
        }
    }

    fn append_child(&mut self, parent: NodeId, child: NodeId) {
        self.detach_from_parent(child);
        self.nodes[child.0].parent = Some(parent);
        self.nodes[parent.0].children.push(child);
    }
}

impl TreeSink for ArenaSink {
    type Handle = NodeId;
    type Output = Dom;

    fn finish(self) -> Dom {
        Dom {
            nodes: self.nodes,
            root: NodeId(0),
        }
    }

    fn parse_error(&mut self, _msg: Cow<'static, str>) {}

    fn get_document(&mut self) -> NodeId {
        NodeId(0)
    }

    fn elem_name<'a>(&'a self, target: &'a NodeId) -> ExpandedName<'a> {
        match &self.nodes[target.0].kind {
            NodeKind::Element(e) => e.name.expanded(),
            _ => panic!("elem_name called on non-element node"),
        }
    }

    fn create_element(
        &mut self,
        name: QualName,
        attrs: Vec<Attribute>,
        _flags: ElementFlags,
    ) -> NodeId {
        let tag = name.local.as_ref().to_ascii_lowercase();
        let attr_pairs = attrs
            .into_iter()
            .map(|a| {
                (
                    a.name.local.as_ref().to_ascii_lowercase(),
                    a.value.to_string(),
                )
            })
            .collect();
        self.alloc(NodeKind::Element(ElementData {
            name,
            tag,
            attrs: attr_pairs,
        }))
    }

    fn create_comment(&mut self, _text: StrTendril) -> NodeId {
        self.alloc(NodeKind::Comment)
    }

    fn create_pi(&mut self, _target: StrTendril, _data: StrTendril) -> NodeId {
        self.alloc(NodeKind::ProcessingInstruction)
    }

    fn append(&mut self, parent: &NodeId, child: NodeOrText<NodeId>) {
        match child {
            NodeOrText::AppendNode(id) => self.append_child(*parent, id),
            NodeOrText::AppendText(text) => {
                // Coalesce adjacent text nodes to keep arena compact and text matching clean.
                if let Some(&last_id) = self.nodes[parent.0].children.last()
                    && let NodeKind::Text(existing) = &mut self.nodes[last_id.0].kind
                {
                    existing.push_str(&text);
                    return;
                }
                let tid = self.alloc(NodeKind::Text(text.to_string()));
                self.append_child(*parent, tid);
            }
        }
    }

    fn append_based_on_parent_node(
        &mut self,
        element: &NodeId,
        prev_element: &NodeId,
        child: NodeOrText<NodeId>,
    ) {
        let has_parent = self.nodes[element.0].parent.is_some();
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &mut self,
        _name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
        let id = self.alloc(NodeKind::Doctype);
        self.append_child(NodeId(0), id);
    }

    fn get_template_contents(&mut self, target: &NodeId) -> NodeId {
        *target
    }

    fn same_node(&self, x: &NodeId, y: &NodeId) -> bool {
        x == y
    }

    fn set_quirks_mode(&mut self, mode: QuirksMode) {
        self.quirks = mode;
    }

    fn append_before_sibling(&mut self, sibling: &NodeId, new_node: NodeOrText<NodeId>) {
        let Some(parent_id) = self.nodes[sibling.0].parent else {
            return;
        };
        let insert_id = match new_node {
            NodeOrText::AppendNode(id) => {
                self.detach_from_parent(id);
                id
            }
            NodeOrText::AppendText(text) => self.alloc(NodeKind::Text(text.to_string())),
        };
        self.nodes[insert_id.0].parent = Some(parent_id);
        if let Some(pos) = self.nodes[parent_id.0]
            .children
            .iter()
            .position(|&c| c == *sibling)
        {
            self.nodes[parent_id.0].children.insert(pos, insert_id);
        } else {
            self.nodes[parent_id.0].children.push(insert_id);
        }
    }

    fn add_attrs_if_missing(&mut self, target: &NodeId, attrs: Vec<Attribute>) {
        if let NodeKind::Element(elem) = &mut self.nodes[target.0].kind {
            for attr in attrs {
                let key = attr.name.local.as_ref().to_ascii_lowercase();
                if !elem.attrs.iter().any(|(k, _)| k == &key) {
                    elem.attrs.push((key, attr.value.to_string()));
                }
            }
        }
    }

    fn remove_from_parent(&mut self, target: &NodeId) {
        self.detach_from_parent(*target);
    }

    fn reparent_children(&mut self, node: &NodeId, new_parent: &NodeId) {
        let children = std::mem::take(&mut self.nodes[node.0].children);
        for child in children {
            self.append_child(*new_parent, child);
        }
    }
}

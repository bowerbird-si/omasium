//! Composable Playwright-style locator & selector engine, compact ARIA
//! snapshot refs, strict-mode disambiguation, and CEF 158 CDP/AX resolution
//! planning (`docs/cli.md`, `docs/phase-3-compat-matrix.md`).

use crate::error::{AutomationError, CandidateSummary};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;

/// Text matching predicate used by `.filter(has_text / has_not_text)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum TextMatcher {
    /// Case-insensitive whitespace-normalized substring match.
    Contains(String),
    /// Exact trimmed string match.
    Exact(String),
    /// Regular expression match.
    Regex(String),
}

impl TextMatcher {
    /// Evaluate this text matcher against `haystack`.
    pub fn matches(&self, haystack: &str) -> Result<bool, AutomationError> {
        match self {
            Self::Contains(needle) => Ok(normalize_ws(haystack)
                .to_lowercase()
                .contains(&normalize_ws(needle).to_lowercase())),
            Self::Exact(expected) => Ok(normalize_ws(haystack) == normalize_ws(expected)),
            Self::Regex(pattern) => {
                let re = Regex::new(pattern).map_err(|err| {
                    AutomationError::InvalidLocator(format!(
                        "invalid filter regex '{pattern}': {err}"
                    ))
                })?;
                Ok(re.is_match(haystack))
            }
        }
    }
}

/// Optional options for `get_by_role`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub exact: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pressed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<u8>,
}

/// Single selector atom within a chained [`Locator`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SelectorAtom {
    Role {
        role: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default)]
        exact: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checked: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pressed: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expanded: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        level: Option<u8>,
    },
    Text {
        text: String,
        #[serde(default)]
        exact: bool,
    },
    Label {
        text: String,
        #[serde(default)]
        exact: bool,
    },
    Placeholder {
        text: String,
        #[serde(default)]
        exact: bool,
    },
    TestId {
        id: String,
    },
    Css {
        selector: String,
    },
    /// Compact ARIA snapshot ref (e.g. `@e14`), invalidated on document revision change.
    SnapshotRef {
        ref_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bound_revision: Option<u64>,
    },
}

impl fmt::Display for SelectorAtom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Role {
                role,
                name,
                exact,
                checked,
                disabled,
                pressed,
                expanded,
                level,
            } => {
                write!(f, "role={role}")?;
                if let Some(n) = name {
                    write!(f, "[name={}]", quote_string(n))?;
                }
                if *exact {
                    f.write_str("[exact]")?;
                }
                if let Some(c) = checked {
                    write!(f, "[checked={c}]")?;
                }
                if let Some(d) = disabled {
                    write!(f, "[disabled={d}]")?;
                }
                if let Some(p) = pressed {
                    write!(f, "[pressed={p}]")?;
                }
                if let Some(e) = expanded {
                    write!(f, "[expanded={e}]")?;
                }
                if let Some(l) = level {
                    write!(f, "[level={l}]")?;
                }
                Ok(())
            }
            Self::Text { text, exact } => {
                write!(f, "text={}", quote_string(text))?;
                if *exact {
                    f.write_str("[exact]")?;
                }
                Ok(())
            }
            Self::Label { text, exact } => {
                write!(f, "label={}", quote_string(text))?;
                if *exact {
                    f.write_str("[exact]")?;
                }
                Ok(())
            }
            Self::Placeholder { text, exact } => {
                write!(f, "placeholder={}", quote_string(text))?;
                if *exact {
                    f.write_str("[exact]")?;
                }
                Ok(())
            }
            Self::TestId { id } => write!(f, "testid={}", quote_string(id)),
            Self::Css { selector } => write!(f, "css={selector}"),
            Self::SnapshotRef {
                ref_id,
                bound_revision,
            } => {
                f.write_str(ref_id)?;
                if let Some(rev) = bound_revision {
                    write!(f, "@rev{rev}")?;
                }
                Ok(())
            }
        }
    }
}

/// Filter applied to a locator segment (`.filter(...)`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocatorFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_text: Option<TextMatcher>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_not_text: Option<TextMatcher>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_locator: Option<Box<Locator>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_not_locator: Option<Box<Locator>>,
}

impl LocatorFilter {
    #[must_use]
    pub fn has_text(text: impl Into<String>) -> Self {
        Self {
            has_text: Some(TextMatcher::Contains(text.into())),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn has_not_text(text: impl Into<String>) -> Self {
        Self {
            has_not_text: Some(TextMatcher::Contains(text.into())),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn has_locator(locator: Locator) -> Self {
        Self {
            has_locator: Some(Box::new(locator)),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn has_not_locator(locator: Locator) -> Self {
        Self {
            has_not_locator: Some(Box::new(locator)),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.has_text.is_none()
            && self.has_not_text.is_none()
            && self.has_locator.is_none()
            && self.has_not_locator.is_none()
    }
}

/// Positional disambiguator applied to a locator segment (`.first()`, `.last()`, `.nth(i)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NthSelector {
    First,
    Last,
    /// Zero-based index (negative indices count from the end, e.g. `-1` is last).
    Index(isize),
}

impl NthSelector {
    /// Apply positional selection to a slice of candidates.
    #[must_use]
    pub fn select<T>(&self, mut items: Vec<T>) -> Vec<T> {
        if items.is_empty() {
            return items;
        }
        let target_idx = match *self {
            Self::First => Some(0),
            Self::Last => Some(items.len() - 1),
            Self::Index(i) if i >= 0 => usize::try_from(i).ok().filter(|&idx| idx < items.len()),
            Self::Index(i) => {
                let len = items.len() as isize;
                let adjusted = len + i;
                usize::try_from(adjusted)
                    .ok()
                    .filter(|&idx| idx < items.len())
            }
        };
        match target_idx {
            Some(idx) => vec![items.swap_remove(idx)],
            None => Vec::new(),
        }
    }
}

impl fmt::Display for NthSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::First => f.write_str("first()"),
            Self::Last => f.write_str("last()"),
            Self::Index(i) => write!(f, "nth({i})"),
        }
    }
}

/// One hop in a chained locator expression, with optional filters and positional index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocatorSegment {
    pub atom: SelectorAtom,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<LocatorFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nth: Option<NthSelector>,
    /// Open Shadow DOM piercing is enabled by default, matching Playwright semantics.
    #[serde(default = "default_true")]
    pub pierce_shadow_dom: bool,
}

const fn default_true() -> bool {
    true
}

impl LocatorSegment {
    #[must_use]
    pub fn new(atom: SelectorAtom) -> Self {
        Self {
            atom,
            filters: Vec::new(),
            nth: None,
            pierce_shadow_dom: true,
        }
    }
}

/// Composable Playwright-style locator supporting chained segments (`>>`),
/// filters (`.filter(...)`), positional indexing (`.nth()`, `.first()`, `.last()`),
/// open Shadow DOM piercing, compact snapshot refs (`@e14`), and cross-origin
/// OOPIF frame locator chains (`.frame_locator(...)`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Locator {
    /// Ordered chain of frame selectors (supporting nested same-origin and cross-origin OOPIFs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frame_chain: Vec<Locator>,
    /// Ordered selector segments evaluated within the innermost resolved frame.
    pub segments: Vec<LocatorSegment>,
}

impl Locator {
    /// Parse a Playwright-style locator string (supporting `>>` chains, `frame=...`,
    /// `role=`, `text=`, `label=`, `placeholder=`, `testid=`, `css=`, `nth=`, and `@e14` refs).
    pub fn parse(input: &str) -> Result<Self, AutomationError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(AutomationError::InvalidLocator(
                "locator expression cannot be empty".to_owned(),
            ));
        }

        let raw_parts = split_chain_segments(trimmed)?;
        let mut frame_chain = Vec::new();
        let mut segments: Vec<LocatorSegment> = Vec::new();

        for part in raw_parts {
            let part = part.trim();
            if part.is_empty() {
                return Err(AutomationError::InvalidLocator(format!(
                    "empty segment around '>>' in '{input}'"
                )));
            }

            if let Some(frame_expr) = part.strip_prefix("frame=") {
                if !segments.is_empty() {
                    return Err(AutomationError::InvalidLocator(
                        "`frame=` must precede inner document segments".to_owned(),
                    ));
                }
                let frame_loc = Self::parse(frame_expr.trim())?;
                frame_chain.push(frame_loc);
                continue;
            }

            if let Some(nth_expr) = part.strip_prefix("nth=") {
                let Some(last_seg) = segments.last_mut() else {
                    return Err(AutomationError::InvalidLocator(
                        "`nth=` cannot appear as the first segment".to_owned(),
                    ));
                };
                last_seg.nth = Some(parse_nth_expr(nth_expr.trim())?);
                continue;
            }

            let atom = parse_selector_atom(part)?;
            segments.push(LocatorSegment::new(atom));
        }

        if segments.is_empty() {
            return Err(AutomationError::InvalidLocator(format!(
                "locator '{input}' contains no target element segment"
            )));
        }

        Ok(Self {
            frame_chain,
            segments,
        })
    }

    /// Construct a `role=<role>` locator (`get_by_role`).
    #[must_use]
    pub fn from_role(role: impl Into<String>, opts: RoleOptions) -> Self {
        Self {
            frame_chain: Vec::new(),
            segments: vec![LocatorSegment::new(SelectorAtom::Role {
                role: role.into().trim().to_ascii_lowercase(),
                name: opts.name,
                exact: opts.exact,
                checked: opts.checked,
                disabled: opts.disabled,
                pressed: opts.pressed,
                expanded: opts.expanded,
                level: opts.level,
            })],
        }
    }

    /// Construct a `text="..."` locator (`get_by_text`).
    #[must_use]
    pub fn from_text(text: impl Into<String>, exact: bool) -> Self {
        Self {
            frame_chain: Vec::new(),
            segments: vec![LocatorSegment::new(SelectorAtom::Text {
                text: text.into(),
                exact,
            })],
        }
    }

    /// Construct a `label="..."` locator (`get_by_label`).
    #[must_use]
    pub fn from_label(text: impl Into<String>, exact: bool) -> Self {
        Self {
            frame_chain: Vec::new(),
            segments: vec![LocatorSegment::new(SelectorAtom::Label {
                text: text.into(),
                exact,
            })],
        }
    }

    /// Construct a `placeholder="..."` locator (`get_by_placeholder`).
    #[must_use]
    pub fn from_placeholder(text: impl Into<String>, exact: bool) -> Self {
        Self {
            frame_chain: Vec::new(),
            segments: vec![LocatorSegment::new(SelectorAtom::Placeholder {
                text: text.into(),
                exact,
            })],
        }
    }

    /// Construct a `testid="..."` locator (`get_by_test_id`).
    #[must_use]
    pub fn from_test_id(id: impl Into<String>) -> Self {
        Self {
            frame_chain: Vec::new(),
            segments: vec![LocatorSegment::new(SelectorAtom::TestId { id: id.into() })],
        }
    }

    /// Construct a `css=...` locator.
    #[must_use]
    pub fn from_css(selector: impl Into<String>) -> Self {
        Self {
            frame_chain: Vec::new(),
            segments: vec![LocatorSegment::new(SelectorAtom::Css {
                selector: selector.into(),
            })],
        }
    }

    /// Construct a compact snapshot ref locator (`@e14`), optionally bound to a
    /// specific document revision so stale refs are rejected immediately.
    pub fn from_ref(
        ref_id: impl Into<String>,
        bound_revision: Option<u64>,
    ) -> Result<Self, AutomationError> {
        let raw = ref_id.into();
        let canonical = normalize_snapshot_ref(&raw)?;
        Ok(Self {
            frame_chain: Vec::new(),
            segments: vec![LocatorSegment::new(SelectorAtom::SnapshotRef {
                ref_id: canonical,
                bound_revision,
            })],
        })
    }

    /// Scope this locator inside a frame selector (supports nested cross-origin OOPIFs).
    #[must_use]
    pub fn in_frame(mut self, frame_selector: Locator) -> Self {
        let mut chain = vec![frame_selector];
        chain.extend(self.frame_chain);
        self.frame_chain = chain;
        self
    }

    /// Prepend an entire frame chain (used by `FrameLocator::locator`).
    #[must_use]
    pub fn with_frame_chain(mut self, mut prefix: Vec<Locator>) -> Self {
        prefix.extend(self.frame_chain);
        self.frame_chain = prefix;
        self
    }

    /// Chain a child locator beneath this locator (`self >> child`).
    #[must_use]
    pub fn chain(mut self, child: Locator) -> Self {
        self.frame_chain.extend(child.frame_chain);
        self.segments.extend(child.segments);
        self
    }

    /// Parse and chain a child locator expression (`self >> expr`).
    pub fn locator(&self, expr: &str) -> Result<Self, AutomationError> {
        let child = Self::parse(expr)?;
        Ok(self.clone().chain(child))
    }

    /// Attach a [`LocatorFilter`] to the final segment.
    #[must_use]
    pub fn filter(mut self, filter: LocatorFilter) -> Self {
        if !filter.is_empty()
            && let Some(last) = self.segments.last_mut()
        {
            last.filters.push(filter);
        }
        self
    }

    /// Restrict the final segment to the `i`-th match (0-based, negative from end).
    #[must_use]
    pub fn nth(mut self, index: isize) -> Self {
        if let Some(last) = self.segments.last_mut() {
            last.nth = Some(NthSelector::Index(index));
        }
        self
    }

    /// Restrict the final segment to the first match.
    #[must_use]
    pub fn first(mut self) -> Self {
        if let Some(last) = self.segments.last_mut() {
            last.nth = Some(NthSelector::First);
        }
        self
    }

    /// Restrict the final segment to the last match.
    #[must_use]
    pub fn last(mut self) -> Self {
        if let Some(last) = self.segments.last_mut() {
            last.nth = Some(NthSelector::Last);
        }
        self
    }

    /// Control whether open Shadow DOM piercing is active on the final segment.
    #[must_use]
    pub fn pierce_shadow_dom(mut self, pierce: bool) -> Self {
        if let Some(last) = self.segments.last_mut() {
            last.pierce_shadow_dom = pierce;
        }
        self
    }

    /// Return the snapshot ref & optional bound revision if this is a bare `@eN` locator.
    #[must_use]
    pub fn as_snapshot_ref(&self) -> Option<(&str, Option<u64>)> {
        if !self.frame_chain.is_empty() || self.segments.len() != 1 {
            return None;
        }
        match &self.segments[0].atom {
            SelectorAtom::SnapshotRef {
                ref_id,
                bound_revision,
            } => Some((ref_id.as_str(), *bound_revision)),
            _ => None,
        }
    }

    /// Whether this locator crosses at least one iframe boundary.
    #[must_use]
    pub fn crosses_frames(&self) -> bool {
        !self.frame_chain.is_empty()
    }

    /// Compile this locator into a structured CEF 158 in-process CDP / AX evaluation plan.
    #[must_use]
    pub fn compile_resolution_plan(&self) -> ResolutionPlan {
        compile_resolution_plan(self)
    }
}

impl fmt::Display for Locator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        for frame in &self.frame_chain {
            parts.push(format!("frame={frame}"));
        }
        for seg in &self.segments {
            let mut s = seg.atom.to_string();
            for flt in &seg.filters {
                if let Some(ht) = &flt.has_text {
                    s.push_str(&format!(".filter(has_text={ht:?})"));
                }
                if let Some(hnt) = &flt.has_not_text {
                    s.push_str(&format!(".filter(has_not_text={hnt:?})"));
                }
                if let Some(hl) = &flt.has_locator {
                    s.push_str(&format!(".filter(has_locator={hl})"));
                }
                if let Some(hnl) = &flt.has_not_locator {
                    s.push_str(&format!(".filter(has_not_locator={hnl})"));
                }
            }
            if let Some(nth) = seg.nth {
                s.push_str(&format!(".{nth}"));
            }
            parts.push(s);
        }
        f.write_str(&parts.join(" >> "))
    }
}

/// Playwright-style frame locator handle supporting nested same-origin and
/// cross-origin OOPIF target chains (`page:frame_locator(sel)`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameLocator {
    pub frame_chain: Vec<Locator>,
}

impl FrameLocator {
    /// Create a [`FrameLocator`] from a selector string (e.g. `iframe#checkout` or `css=iframe[name="pay"]`).
    pub fn parse(selector: &str) -> Result<Self, AutomationError> {
        let loc = parse_frame_selector(selector)?;
        Ok(Self {
            frame_chain: vec![loc],
        })
    }

    /// Nest another iframe inside this frame locator (supports arbitrary OOPIF chains).
    pub fn frame_locator(&self, selector: &str) -> Result<Self, AutomationError> {
        let inner = parse_frame_selector(selector)?;
        let mut chain = self.frame_chain.clone();
        chain.push(inner);
        Ok(Self { frame_chain: chain })
    }

    /// Build an element locator scoped inside this frame chain.
    pub fn locator(&self, expr: &str) -> Result<Locator, AutomationError> {
        let inner = Locator::parse(expr)?;
        Ok(inner.with_frame_chain(self.frame_chain.clone()))
    }

    #[must_use]
    pub fn get_by_role(&self, role: impl Into<String>, opts: RoleOptions) -> Locator {
        Locator::from_role(role, opts).with_frame_chain(self.frame_chain.clone())
    }

    #[must_use]
    pub fn get_by_text(&self, text: impl Into<String>, exact: bool) -> Locator {
        Locator::from_text(text, exact).with_frame_chain(self.frame_chain.clone())
    }

    #[must_use]
    pub fn get_by_label(&self, text: impl Into<String>, exact: bool) -> Locator {
        Locator::from_label(text, exact).with_frame_chain(self.frame_chain.clone())
    }

    #[must_use]
    pub fn get_by_placeholder(&self, text: impl Into<String>, exact: bool) -> Locator {
        Locator::from_placeholder(text, exact).with_frame_chain(self.frame_chain.clone())
    }

    #[must_use]
    pub fn get_by_test_id(&self, id: impl Into<String>) -> Locator {
        Locator::from_test_id(id).with_frame_chain(self.frame_chain.clone())
    }
}

/// Parse a frame selector accepting either explicit prefixes (`css=...`, `role=iframe[...]`)
/// or bare CSS selectors like `iframe#billing`.
pub fn parse_frame_selector(selector: &str) -> Result<Locator, AutomationError> {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return Err(AutomationError::InvalidLocator(
            "frame selector cannot be empty".to_owned(),
        ));
    }
    if has_explicit_prefix(trimmed) || trimmed.starts_with('@') {
        Locator::parse(trimmed)
    } else {
        Ok(Locator::from_css(trimmed))
    }
}

/// Enforce Playwright strict single-match semantics:
/// - `0` matches -> [`AutomationError::NotFound`]
/// - `1` match -> `Ok(item)`
/// - `> 1` matches -> [`AutomationError::AmbiguousMatch`] with rich candidate summaries
pub fn resolve_strict<T, F>(
    locator: &Locator,
    mut matches: Vec<T>,
    summarize: F,
) -> Result<T, AutomationError>
where
    F: Fn(&T) -> CandidateSummary,
{
    match matches.len() {
        0 => Err(AutomationError::NotFound {
            locator: locator.to_string(),
        }),
        1 => Ok(matches.remove(0)),
        _ => {
            let candidates = matches.iter().map(summarize).collect();
            Err(AutomationError::AmbiguousMatch {
                locator: locator.to_string(),
                candidates,
            })
        }
    }
}

/// State declared by a widget and the selection labels it exposes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ControlState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expanded: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multiselectable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub controls: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_descendant: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_items: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_items_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options_truncated: Option<bool>,
}

/// Single ARIA snapshot node assigned a compact `@eN` reference valid ONLY for
/// its snapshot's `document_revision`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotNode {
    pub ref_id: String,
    pub node_id: String,
    pub frame_id: String,
    pub role: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    #[serde(flatten)]
    pub state: ControlState,
    #[serde(default)]
    pub in_shadow_dom: bool,
    #[serde(default)]
    pub depth: usize,
}

/// Compact Playwright-style ARIA snapshot bound to a concrete `document_revision`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AriaSnapshot {
    pub tab_id: String,
    pub url: String,
    pub title: String,
    pub document_revision: u64,
    pub nodes: Vec<SnapshotNode>,
    #[serde(default)]
    pub ref_index: BTreeMap<String, usize>,
}

impl AriaSnapshot {
    /// Build an indexed [`AriaSnapshot`] assigning sequential `@e1`, `@e2`, ... refs.
    #[must_use]
    pub fn new(
        tab_id: impl Into<String>,
        url: impl Into<String>,
        title: impl Into<String>,
        document_revision: u64,
        mut nodes: Vec<SnapshotNode>,
    ) -> Self {
        let mut ref_index = BTreeMap::new();
        for (idx, node) in nodes.iter_mut().enumerate() {
            if node.ref_id.is_empty() {
                node.ref_id = format!("@e{}", idx + 1);
            }
            ref_index.insert(node.ref_id.clone(), idx);
        }
        Self {
            tab_id: tab_id.into(),
            url: url.into(),
            title: title.into(),
            document_revision,
            nodes,
            ref_index,
        }
    }

    /// Look up a compact snapshot ref (`@e14`), strictly rejecting stale document revisions.
    pub fn resolve_ref(
        &self,
        ref_id: &str,
        current_revision: u64,
    ) -> Result<&SnapshotNode, AutomationError> {
        let canonical = normalize_snapshot_ref(ref_id)?;
        if self.document_revision != current_revision {
            return Err(AutomationError::StaleSnapshotRef {
                ref_id: canonical,
                expected_revision: self.document_revision,
                current_revision,
            });
        }
        self.ref_index
            .get(&canonical)
            .and_then(|&idx| self.nodes.get(idx))
            .ok_or(AutomationError::NotFound { locator: canonical })
    }

    /// Keep the continuation ahead of the rows in clients that clip long text.
    #[must_use]
    pub fn paged_text(&self, offset: usize, total: usize) -> (String, Option<usize>) {
        let end = offset.saturating_add(self.nodes.len());
        let next = (end < total).then_some(end);
        let mut compact = self.to_compact_text();
        if let Some(next) = next {
            compact.insert_str(
                0,
                &format!(
                    "# truncated=true offset={offset} next_offset={next} total_nodes={total}\n"
                ),
            );
        }
        (compact, next)
    }

    /// Render a compact YAML-like Playwright ARIA snapshot text block.
    #[must_use]
    pub fn to_compact_text(&self) -> String {
        let mut out = format!(
            "# snapshot tab={} rev={} url={} title={:?}\n",
            self.tab_id, self.document_revision, self.url, self.title
        );
        for node in &self.nodes {
            let indent = "  ".repeat(node.depth);
            let mut attrs = Vec::new();
            if node.disabled {
                attrs.push("disabled".to_owned());
            }
            if let Some(c) = node.checked {
                attrs.push(format!("checked={c}"));
            }
            let state = &node.state;
            for (key, value) in [
                ("expanded", state.expanded),
                ("selected", state.selected),
                ("multiselectable", state.multiselectable),
            ] {
                if let Some(value) = value {
                    attrs.push(format!("{key}={value}"));
                }
            }
            if let Some(id) = &state.controls {
                attrs.push(format!("controls={id:?}"));
            }
            if let Some(id) = &state.active_descendant {
                attrs.push(format!("active_descendant={id:?}"));
            }
            if let Some(count) = state.selected_count {
                attrs.push(format!(
                    "selected_count={count} selected_items={:?}",
                    state.selected_items.as_deref().unwrap_or_default()
                ));
            }
            if state.selected_items_truncated == Some(true) {
                attrs.push("selected_items_truncated=true".into());
            }
            if let Some(options) = &state.options
                && !options.is_empty()
            {
                attrs.push(format!("options={options:?}"));
            }
            if state.options_truncated == Some(true) {
                attrs.push("options_truncated=true".into());
            }
            if node.in_shadow_dom {
                attrs.push("shadow".to_owned());
            }
            let attr_str = if attrs.is_empty() {
                String::new()
            } else {
                format!(" ({})", attrs.join(", "))
            };
            let val_str = node
                .value
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(|v| format!(" value={v:?}"))
                .unwrap_or_default();
            if node.name.is_empty() {
                out.push_str(&format!(
                    "{indent}- {} [{}]{attr_str}{val_str}\n",
                    node.role, node.ref_id
                ));
            } else {
                out.push_str(&format!(
                    "{indent}- {} {:?} [{}]{attr_str}{val_str}\n",
                    node.role, node.name, node.ref_id
                ));
            }
        }
        out
    }
}

/// Structured in-process CDP command emitted by the resolution & actionability planners
/// (dispatched over CEF's `CefBrowserHost::SendDevToolsMessage` with zero open debug ports).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CdpCommand {
    /// Optional flattened OOPIF `sessionId` returned by `Target.setAutoAttach(flatten: true)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub method: String,
    pub params: Value,
}

impl CdpCommand {
    #[must_use]
    pub fn main_target(method: impl Into<String>, params: Value) -> Self {
        Self {
            session_id: None,
            method: method.into(),
            params,
        }
    }

    #[must_use]
    pub fn on_session(
        session_id: impl Into<String>,
        method: impl Into<String>,
        params: Value,
    ) -> Self {
        Self {
            session_id: Some(session_id.into()),
            method: method.into(),
            params,
        }
    }
}

/// Single frame boundary hop in a compiled [`ResolutionPlan`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameHopPlan {
    pub hop_index: usize,
    pub frame_selector: String,
    pub requires_oopif_auto_attach: bool,
}

/// Compiled CEF 158 CDP / Accessibility evaluation plan for a [`Locator`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolutionPlan {
    pub locator_summary: String,
    /// True when targeting frames so CEF 158 bridges cross-origin OOPIFs via flattened CDP sessions
    /// (`docs/phase-3-compat-matrix.md` §3.2).
    pub enable_oopif_auto_attach: bool,
    /// True when open Shadow DOM roots must be traversed (`DOM.getDocument { pierce: true }`).
    pub pierce_open_shadow_dom: bool,
    pub frame_hops: Vec<FrameHopPlan>,
    pub steps: Vec<CdpCommand>,
}

/// Compile a [`Locator`] into a structured in-process CEF 158 CDP / AX resolution plan.
#[must_use]
pub fn compile_resolution_plan(locator: &Locator) -> ResolutionPlan {
    let enable_oopif_auto_attach = !locator.frame_chain.is_empty();
    let pierce_open_shadow_dom = locator.segments.iter().any(|s| s.pierce_shadow_dom);
    let mut steps = Vec::new();
    let mut frame_hops = Vec::new();

    if enable_oopif_auto_attach {
        // Empirical CEF 158 requirement (docs/phase-3-compat-matrix.md §3.2):
        // Main-target Page.getFrameTree omits cross-origin OOPIFs; flattened
        // Target.setAutoAttach attaches child OOPIF sessions in-process with zero open port.
        steps.push(CdpCommand::main_target(
            "Target.setAutoAttach",
            json!({
                "autoAttach": true,
                "waitForDebuggerOnStart": false,
                "flatten": true,
            }),
        ));
        steps.push(CdpCommand::main_target("Page.getFrameTree", json!({})));

        for (idx, frame_loc) in locator.frame_chain.iter().enumerate() {
            frame_hops.push(FrameHopPlan {
                hop_index: idx,
                frame_selector: frame_loc.to_string(),
                requires_oopif_auto_attach: true,
            });
            steps.push(CdpCommand::main_target(
                "DOM.getDocument",
                json!({
                    "depth": -1,
                    "pierce": true,
                }),
            ));
            steps.push(CdpCommand::main_target(
                "DOM.describeNode",
                json!({
                    "frame_hop": idx,
                    "selector": frame_loc.to_string(),
                    "pierce": true,
                }),
            ));
        }
    }

    let needs_ax_tree = locator.segments.iter().any(|seg| {
        matches!(
            seg.atom,
            SelectorAtom::Role { .. }
                | SelectorAtom::Label { .. }
                | SelectorAtom::SnapshotRef { .. }
        )
    });
    let needs_dom_tree = pierce_open_shadow_dom
        || locator.segments.iter().any(|seg| {
            matches!(
                seg.atom,
                SelectorAtom::Css { .. }
                    | SelectorAtom::TestId { .. }
                    | SelectorAtom::Placeholder { .. }
                    | SelectorAtom::Text { .. }
            )
        });

    if needs_ax_tree {
        steps.push(CdpCommand::main_target(
            "Accessibility.getFullAXTree",
            json!({
                "frame_hops": frame_hops.len(),
            }),
        ));
    }

    if needs_dom_tree {
        steps.push(CdpCommand::main_target(
            "DOM.getDocument",
            json!({
                "depth": -1,
                "pierce": pierce_open_shadow_dom,
            }),
        ));
    }

    for (idx, seg) in locator.segments.iter().enumerate() {
        steps.push(CdpCommand::main_target(
            "Omasium.querySegment",
            json!({
                "segment_index": idx,
                "atom": seg.atom,
                "filters": seg.filters,
                "nth": seg.nth,
                "pierce_shadow_dom": seg.pierce_shadow_dom,
            }),
        ));
    }

    ResolutionPlan {
        locator_summary: locator.to_string(),
        enable_oopif_auto_attach,
        pierce_open_shadow_dom,
        frame_hops,
        steps,
    }
}

/// Normalize whitespace (collapsing runs of Unicode whitespace into a single ASCII space).
#[must_use]
pub fn normalize_ws(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Match accessible/visible text according to Playwright `exact` semantics.
#[must_use]
pub fn text_matches(haystack: &str, needle: &str, exact: bool) -> bool {
    let norm_haystack = normalize_ws(haystack);
    let norm_needle = normalize_ws(needle);
    if exact {
        norm_haystack == norm_needle
    } else {
        norm_haystack
            .to_lowercase()
            .contains(&norm_needle.to_lowercase())
    }
}

/// Validate and canonicalize a compact snapshot ref (`@e14` or `e14` -> `@e14`).
pub fn normalize_snapshot_ref(raw: &str) -> Result<String, AutomationError> {
    let trimmed = raw.trim();
    let body = trimmed.strip_prefix('@').unwrap_or(trimmed);
    if body.is_empty()
        || !body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(AutomationError::InvalidLocator(format!(
            "invalid snapshot ref '{raw}': expected '@e<N>'"
        )));
    }
    Ok(format!("@{body}"))
}

// -----------------------------------------------------------------------------
// Parser internals
// -----------------------------------------------------------------------------

fn has_explicit_prefix(s: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "role=",
        "text=",
        "label=",
        "placeholder=",
        "testid=",
        "css=",
        "frame=",
        "nth=",
    ];
    PREFIXES.iter().any(|p| s.starts_with(p))
}

/// Split an expression on `>>` tokens outside of single/double quotes and `[...]` brackets.
fn split_chain_segments(input: &str) -> Result<Vec<String>, AutomationError> {
    let bytes = input.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_quote: Option<u8> = None;
    let mut bracket_depth: usize = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => {
                in_quote = Some(b);
                i += 1;
            }
            b'[' => {
                bracket_depth += 1;
                i += 1;
            }
            b']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                i += 1;
            }
            b'>' if bracket_depth == 0 && i + 1 < bytes.len() && bytes[i + 1] == b'>' => {
                parts.push(input[start..i].to_owned());
                i += 2;
                start = i;
            }
            _ => {
                i += 1;
            }
        }
    }

    if in_quote.is_some() {
        return Err(AutomationError::InvalidLocator(format!(
            "unterminated quoted string in locator '{input}'"
        )));
    }
    if bracket_depth != 0 {
        return Err(AutomationError::InvalidLocator(format!(
            "unclosed '[' attribute bracket in locator '{input}'"
        )));
    }

    parts.push(input[start..].to_owned());
    Ok(parts)
}

fn parse_nth_expr(raw: &str) -> Result<NthSelector, AutomationError> {
    if raw.eq_ignore_ascii_case("first") {
        return Ok(NthSelector::First);
    }
    if raw.eq_ignore_ascii_case("last") {
        return Ok(NthSelector::Last);
    }
    raw.parse::<isize>()
        .map(NthSelector::Index)
        .map_err(|_| AutomationError::InvalidLocator(format!("invalid nth selector '{raw}'")))
}

fn parse_selector_atom(segment: &str) -> Result<SelectorAtom, AutomationError> {
    if let Some(rest) = segment.strip_prefix('@') {
        // Allow optional `@e14@rev3` revision binding.
        if let Some((ref_part, rev_part)) = rest.split_once("@rev") {
            let ref_id = normalize_snapshot_ref(ref_part)?;
            let rev = rev_part.parse::<u64>().map_err(|_| {
                AutomationError::InvalidLocator(format!(
                    "invalid document revision suffix in snapshot ref '{segment}'"
                ))
            })?;
            return Ok(SelectorAtom::SnapshotRef {
                ref_id,
                bound_revision: Some(rev),
            });
        }
        let ref_id = normalize_snapshot_ref(segment)?;
        return Ok(SelectorAtom::SnapshotRef {
            ref_id,
            bound_revision: None,
        });
    }

    if let Some(rest) = segment.strip_prefix("role=") {
        return parse_role_atom(rest);
    }
    if let Some(rest) = segment.strip_prefix("text=") {
        let (text, exact) = parse_value_with_optional_exact(rest, "text")?;
        return Ok(SelectorAtom::Text { text, exact });
    }
    if let Some(rest) = segment.strip_prefix("label=") {
        let (text, exact) = parse_value_with_optional_exact(rest, "label")?;
        return Ok(SelectorAtom::Label { text, exact });
    }
    if let Some(rest) = segment.strip_prefix("placeholder=") {
        let (text, exact) = parse_value_with_optional_exact(rest, "placeholder")?;
        return Ok(SelectorAtom::Placeholder { text, exact });
    }
    if let Some(rest) = segment.strip_prefix("testid=") {
        let id = unquote_or_raw(rest.trim())?;
        if id.is_empty() {
            return Err(AutomationError::InvalidLocator(
                "testid selector cannot be empty".to_owned(),
            ));
        }
        return Ok(SelectorAtom::TestId { id });
    }
    if let Some(rest) = segment.strip_prefix("css=") {
        let sel = rest.trim();
        if sel.is_empty() {
            return Err(AutomationError::InvalidLocator(
                "css selector cannot be empty".to_owned(),
            ));
        }
        return Ok(SelectorAtom::Css {
            selector: sel.to_owned(),
        });
    }

    // Bare CSS selector fallback (standard Playwright `page.locator("button.primary")` style).
    Ok(SelectorAtom::Css {
        selector: segment.to_owned(),
    })
}

fn parse_role_atom(rest: &str) -> Result<SelectorAtom, AutomationError> {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return Err(AutomationError::InvalidLocator(
            "role selector requires a role name (e.g. role=button)".to_owned(),
        ));
    }

    let (role_part, attrs_part) = match trimmed.find('[') {
        Some(idx) => (&trimmed[..idx], &trimmed[idx..]),
        None => (trimmed, ""),
    };

    let role = role_part.trim().to_ascii_lowercase();
    if role.is_empty()
        || !role
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(AutomationError::InvalidLocator(format!(
            "invalid ARIA role '{role_part}'"
        )));
    }

    let mut name = None;
    let mut exact = false;
    let mut checked = None;
    let mut disabled = None;
    let mut pressed = None;
    let mut expanded = None;
    let mut level = None;

    for attr in parse_bracket_attrs(attrs_part)? {
        if let Some((k, v)) = split_attr_kv(&attr) {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "name" => {
                    name = Some(unquote_or_raw(val)?);
                }
                "exact" => {
                    exact = parse_bool_attr("exact", val)?;
                }
                "checked" => {
                    checked = Some(parse_bool_attr("checked", val)?);
                }
                "disabled" => {
                    disabled = Some(parse_bool_attr("disabled", val)?);
                }
                "pressed" => {
                    pressed = Some(parse_bool_attr("pressed", val)?);
                }
                "expanded" => {
                    expanded = Some(parse_bool_attr("expanded", val)?);
                }
                "level" => {
                    level = Some(val.parse::<u8>().map_err(|_| {
                        AutomationError::InvalidLocator(format!(
                            "invalid heading level '{val}' in role selector"
                        ))
                    })?);
                }
                other => {
                    return Err(AutomationError::InvalidLocator(format!(
                        "unsupported role attribute '{other}'"
                    )));
                }
            }
        } else {
            let flag = attr.trim().to_ascii_lowercase();
            match flag.as_str() {
                "exact" => exact = true,
                "checked" => checked = Some(true),
                "disabled" => disabled = Some(true),
                "pressed" => pressed = Some(true),
                "expanded" => expanded = Some(true),
                other => {
                    return Err(AutomationError::InvalidLocator(format!(
                        "unsupported role flag '{other}'"
                    )));
                }
            }
        }
    }

    Ok(SelectorAtom::Role {
        role,
        name,
        exact,
        checked,
        disabled,
        pressed,
        expanded,
        level,
    })
}

fn parse_value_with_optional_exact(
    rest: &str,
    kind: &str,
) -> Result<(String, bool), AutomationError> {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return Err(AutomationError::InvalidLocator(format!(
            "{kind} selector value cannot be empty"
        )));
    }

    let (val_part, tail) = if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        let quote = trimmed.as_bytes()[0];
        let mut i = 1usize;
        let bytes = trimmed.as_bytes();
        let mut closed = None;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == quote {
                closed = Some(i);
                break;
            }
            i += 1;
        }
        let Some(end_idx) = closed else {
            return Err(AutomationError::InvalidLocator(format!(
                "unterminated quote in {kind} selector"
            )));
        };
        (&trimmed[..=end_idx], trimmed[end_idx + 1..].trim())
    } else if let Some(bracket_idx) = trimmed.find('[') {
        (trimmed[..bracket_idx].trim(), trimmed[bracket_idx..].trim())
    } else {
        (trimmed, "")
    };

    let value = unquote_or_raw(val_part)?;
    let mut exact = false;
    if !tail.is_empty() {
        for attr in parse_bracket_attrs(tail)? {
            if let Some((k, v)) = split_attr_kv(&attr) {
                if k.trim().eq_ignore_ascii_case("exact") {
                    exact = parse_bool_attr("exact", v.trim())?;
                } else {
                    return Err(AutomationError::InvalidLocator(format!(
                        "unsupported attribute '{k}' on {kind} selector"
                    )));
                }
            } else if attr.trim().eq_ignore_ascii_case("exact") {
                exact = true;
            } else {
                return Err(AutomationError::InvalidLocator(format!(
                    "unsupported flag '{attr}' on {kind} selector"
                )));
            }
        }
    }

    Ok((value, exact))
}

fn parse_bracket_attrs(mut s: &str) -> Result<Vec<String>, AutomationError> {
    let mut attrs = Vec::new();
    loop {
        s = s.trim();
        if s.is_empty() {
            break;
        }
        if !s.starts_with('[') {
            return Err(AutomationError::InvalidLocator(format!(
                "unexpected trailing tokens '{s}' in selector"
            )));
        }
        let bytes = s.as_bytes();
        let mut i = 1usize;
        let mut in_quote: Option<u8> = None;
        let mut close_idx = None;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = in_quote {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == q {
                    in_quote = None;
                }
                i += 1;
                continue;
            }
            if b == b'"' || b == b'\'' {
                in_quote = Some(b);
                i += 1;
                continue;
            }
            if b == b']' {
                close_idx = Some(i);
                break;
            }
            i += 1;
        }
        let Some(end) = close_idx else {
            return Err(AutomationError::InvalidLocator(format!(
                "unclosed '[' attribute bracket in '{s}'"
            )));
        };
        attrs.push(s[1..end].to_owned());
        s = &s[end + 1..];
    }
    Ok(attrs)
}

fn split_attr_kv(attr: &str) -> Option<(&str, &str)> {
    let bytes = attr.as_bytes();
    let mut in_quote: Option<u8> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            in_quote = Some(b);
            i += 1;
            continue;
        }
        if b == b'=' {
            return Some((&attr[..i], &attr[i + 1..]));
        }
        i += 1;
    }
    None
}

fn parse_bool_attr(name: &str, raw: &str) -> Result<bool, AutomationError> {
    match raw.to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(AutomationError::InvalidLocator(format!(
            "attribute '{name}' expects true/false, got '{raw}'"
        ))),
    }
}

fn unquote_or_raw(raw: &str) -> Result<String, AutomationError> {
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some('\'') => out.push('\''),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => {
                        return Err(AutomationError::InvalidLocator(format!(
                            "dangling escape in quoted string '{raw}'"
                        )));
                    }
                }
            } else {
                out.push(c);
            }
        }
        return Ok(out);
    }
    Ok(s.to_owned())
}

fn quote_string(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    format!("\"{escaped}\"")
}

//! 1:1 Netscape Bookmark HTML parser and exporter (`BWB-1523`, `BWB-1524`, `BWB-1525`).
//!
//! Parses standard `<!DOCTYPE NETSCAPE-Bookmark-file-1>` exports from Chrome,
//! Firefox, Arc, and Vivaldi into:
//! - Lossless flattened path-tagged [`SavedBookmark`] entries (`dev/wayland`, `rust/gpui`)
//! - Optional depth-<=2 [`ColdFolderRestoreSpec`] clusters (gracefully flattening
//!   depth > 2 folders into depth-2 parent pins while preserving full path tags
//!   without data loss)
//!
//! Exports Saved bookmarks and Pinned Folders cleanly back to valid Netscape
//! Bookmark HTML with proper HTML escaping and deterministic ordering.

use crate::bookmarks::SavedBookmark;
use crate::error::LibraryError;
use crate::url::{canonicalize_url, clean_url, normalize_path_tag};
use omasium_core::{
    BrowserState, ColdFolderRestoreSpec, ColdPinSpec, FolderId, FolderKind, MAX_FOLDER_DEPTH,
    OrgScope, ProfileId, UlidGenerator,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Parsed Netscape bookmark tree node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NetscapeNode {
    Folder(NetscapeFolder),
    Bookmark(NetscapeLink),
}

/// Folder (`<DT><H3>...</H3><DL>...</DL>`) parsed from Netscape Bookmark HTML.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetscapeFolder {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_date: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<i64>,
    #[serde(default)]
    pub personal_toolbar_folder: bool,
    #[serde(default)]
    pub unfiled_bookmarks_folder: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub children: Vec<NetscapeNode>,
}

/// Bookmark link (`<DT><A HREF="...">...</A>`) parsed from Netscape Bookmark HTML.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetscapeLink {
    pub title: String,
    pub href: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_date: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcut_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_uri: Option<String>,
}

/// Bookmark entry skipped during import (e.g. `javascript:` bookmarklet or `place:` query).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedBookmark {
    pub title: String,
    pub href: String,
    pub folder_path: Vec<String>,
    pub reason: String,
}

/// Options controlling Netscape Bookmark HTML parsing and conversion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetscapeParseOptions {
    /// Target profile bound to imported bookmarks and cold pins.
    pub profile_id: ProfileId,
    /// When `true`, unwrap top-level browser wrapper containers such as Chrome's
    /// `Bookmarks bar` (`PERSONAL_TOOLBAR_FOLDER="true"`), Firefox's `Bookmarks Toolbar` /
    /// `Bookmarks Menu` / `Other Bookmarks`, or Vivaldi's `Speed Dial` so user folders
    /// start directly at depth 1. Defaults to `false` for exact 1:1 round-trip fidelity.
    pub unwrap_browser_root_folders: bool,
    /// Build depth-<=2 [`ColdFolderRestoreSpec`] clusters alongside flat [`SavedBookmark`]s.
    pub build_cold_folders: bool,
    /// Strip tracking parameters (`utm_*`, `fbclid`, `gclid`, `msclkid`) from imported URLs.
    pub strip_tracking_params: bool,
    /// Initial collapsed state for imported [`ColdFolderRestoreSpec`] folders (`true` = 0 MiB cold).
    pub default_collapsed: bool,
    /// Wall clock timestamp in milliseconds used for ULID generation and fallback `created_at_ms`.
    pub now_wall_ms: u64,
}

impl NetscapeParseOptions {
    /// Create default options bound to `profile_id` and `now_wall_ms`.
    #[must_use]
    pub const fn new(profile_id: ProfileId, now_wall_ms: u64) -> Self {
        Self {
            profile_id,
            unwrap_browser_root_folders: false,
            build_cold_folders: true,
            strip_tracking_params: true,
            default_collapsed: true,
            now_wall_ms,
        }
    }
}

/// Full output of parsing a Netscape Bookmark HTML document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedNetscapeBookmarks {
    /// Document title from `<TITLE>` or `<H1>`, if present.
    pub document_title: Option<String>,
    /// Lossless parsed bookmark tree.
    pub tree: Vec<NetscapeNode>,
    /// Every valid bookmark flattened with full normalized path tags (`dev/wayland`, `rust/gpui`).
    pub saved_bookmarks: Vec<SavedBookmark>,
    /// Depth-<=2 Pinned Folder clusters ready for `BrowserState::restore_cold_folder`.
    pub cold_folders: Vec<ColdFolderRestoreSpec>,
    /// Root-level bookmarks outside any folder (eligible as top-level cold pins).
    pub top_level_pins: Vec<ColdPinSpec>,
    /// Number of folders deeper than `MAX_FOLDER_DEPTH` (2) gracefully flattened into depth-2 clusters.
    pub flattened_deep_folders: usize,
    /// Number of bookmarks originating deeper than `MAX_FOLDER_DEPTH` (2) (preserved without data loss).
    pub flattened_deep_bookmarks: usize,
    /// Entries skipped because of invalid or dangerous/unsupported schemes (`javascript:`, `place:`, etc.).
    pub skipped: Vec<SkippedBookmark>,
}

/// Options for exporting bookmarks and Pinned Folders to Netscape Bookmark HTML.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetscapeExportOptions {
    /// HTML `<TITLE>` and `<H1>` heading.
    pub title: String,
    /// Fallback Unix timestamp (seconds) for folders/pins without explicit `add_date`.
    pub exported_at_secs: i64,
    /// When both `saved_bookmarks` and `pinned_folders`/`top_level_pins` are non-empty,
    /// wrap them into separate `Pinned Folders` and `Saved Bookmarks` top-level folders
    /// so identically named folders never collide.
    pub group_pinned_and_saved: bool,
}

impl Default for NetscapeExportOptions {
    fn default() -> Self {
        Self {
            title: "Bookmarks".to_owned(),
            exported_at_secs: 0,
            group_pinned_and_saved: true,
        }
    }
}

/// Parse a Netscape Bookmark HTML document (Chrome, Firefox, Arc, Vivaldi) into
/// flattened path-tagged [`SavedBookmark`] entries and optional depth-<=2
/// [`ColdFolderRestoreSpec`] clusters.
pub fn parse_netscape_html(
    html: &str,
    options: &NetscapeParseOptions,
    ulids: &mut UlidGenerator,
) -> Result<ParsedNetscapeBookmarks, LibraryError> {
    let raw_parsed = parse_raw_netscape_tree(html)?;
    let effective_tree = if options.unwrap_browser_root_folders {
        unwrap_root_browser_containers(raw_parsed.nodes)
    } else {
        raw_parsed.nodes
    };

    let mut saved_bookmarks = Vec::new();
    let mut skipped = Vec::new();
    let mut flattened_deep_bookmarks = 0usize;

    // 1. Collect ALL valid bookmarks into lossless path-tagged `SavedBookmark` entries.
    let mut folder_path = Vec::new();
    collect_saved_bookmarks(
        &effective_tree,
        &mut folder_path,
        options,
        ulids,
        &mut saved_bookmarks,
        &mut skipped,
        &mut flattened_deep_bookmarks,
    );

    // 2. Optionally build strictly depth-<=2 `ColdFolderRestoreSpec` clusters.
    let mut cold_folders = Vec::new();
    let mut top_level_pins = Vec::new();
    let mut flattened_deep_folders = 0usize;

    if options.build_cold_folders {
        for node in &effective_tree {
            match node {
                NetscapeNode::Bookmark(link) => {
                    if let Some(pin) = link_to_cold_pin(link, options) {
                        top_level_pins.push(pin);
                    }
                }
                NetscapeNode::Folder(folder) => {
                    let spec =
                        build_depth_bounded_folder(folder, 1, options, &mut flattened_deep_folders);
                    cold_folders.push(spec);
                }
            }
        }
    }

    Ok(ParsedNetscapeBookmarks {
        document_title: raw_parsed.document_title,
        tree: effective_tree,
        saved_bookmarks,
        cold_folders,
        top_level_pins,
        flattened_deep_folders,
        flattened_deep_bookmarks,
        skipped,
    })
}

fn collect_saved_bookmarks(
    nodes: &[NetscapeNode],
    folder_path: &mut Vec<String>,
    options: &NetscapeParseOptions,
    ulids: &mut UlidGenerator,
    out: &mut Vec<SavedBookmark>,
    skipped: &mut Vec<SkippedBookmark>,
    flattened_deep_bookmarks: &mut usize,
) {
    for node in nodes {
        match node {
            NetscapeNode::Folder(folder) => {
                let name = folder.title.trim();
                let pushed = !name.is_empty();
                if pushed {
                    folder_path.push(name.to_owned());
                }
                collect_saved_bookmarks(
                    &folder.children,
                    folder_path,
                    options,
                    ulids,
                    out,
                    skipped,
                    flattened_deep_bookmarks,
                );
                if pushed {
                    folder_path.pop();
                }
            }
            NetscapeNode::Bookmark(link) => {
                let cleaned = match clean_url(&link.href, options.strip_tracking_params) {
                    Ok(u) => u,
                    Err(err) => {
                        skipped.push(SkippedBookmark {
                            title: link.title.clone(),
                            href: link.href.clone(),
                            folder_path: folder_path.clone(),
                            reason: err.to_string(),
                        });
                        continue;
                    }
                };
                let canonical = match canonicalize_url(&cleaned) {
                    Ok(u) => u,
                    Err(err) => {
                        skipped.push(SkippedBookmark {
                            title: link.title.clone(),
                            href: link.href.clone(),
                            folder_path: folder_path.clone(),
                            reason: err.to_string(),
                        });
                        continue;
                    }
                };

                if folder_path.len() > usize::from(MAX_FOLDER_DEPTH) {
                    *flattened_deep_bookmarks += 1;
                }

                let title = if link.title.trim().is_empty() {
                    cleaned.clone()
                } else {
                    link.title.trim().to_owned()
                };
                let path_tag = normalize_path_tag(folder_path);
                let sort_key = format!("{:08}", out.len());
                let created_at_ms = link
                    .add_date
                    .and_then(|secs| secs.checked_mul(1000))
                    .unwrap_or_else(|| i64::try_from(options.now_wall_ms).unwrap_or(0));

                out.push(SavedBookmark {
                    id: ulids.generate(options.now_wall_ms),
                    profile_id: options.profile_id,
                    url: cleaned,
                    canonical_url: canonical,
                    title,
                    path_tag,
                    tags: link.tags.clone(),
                    folder_path: folder_path.clone(),
                    sort_key,
                    created_at_ms,
                    add_date_secs: link.add_date,
                    description: link.description.clone(),
                });
            }
        }
    }
}

fn link_to_cold_pin(link: &NetscapeLink, options: &NetscapeParseOptions) -> Option<ColdPinSpec> {
    let cleaned = clean_url(&link.href, options.strip_tracking_params).ok()?;
    let title = if link.title.trim().is_empty() {
        cleaned.clone()
    } else {
        link.title.trim().to_owned()
    };
    Some(ColdPinSpec {
        title,
        home_url: cleaned,
        current_url: None,
        profile_id: options.profile_id,
    })
}

fn build_depth_bounded_folder(
    folder: &NetscapeFolder,
    depth: u8,
    options: &NetscapeParseOptions,
    flattened_deep_folders: &mut usize,
) -> ColdFolderRestoreSpec {
    let mut pins = Vec::new();
    let mut child_folders = Vec::new();

    for child in &folder.children {
        match child {
            NetscapeNode::Bookmark(link) => {
                if let Some(pin) = link_to_cold_pin(link, options) {
                    pins.push(pin);
                }
            }
            NetscapeNode::Folder(sub) => {
                if depth < MAX_FOLDER_DEPTH {
                    child_folders.push(build_depth_bounded_folder(
                        sub,
                        depth + 1,
                        options,
                        flattened_deep_folders,
                    ));
                } else {
                    // Gracefully flatten depth > 2 subtrees directly into this depth-2 folder's pins
                    // so zero bookmarks are lost while strictly honoring `MAX_FOLDER_DEPTH = 2`.
                    flatten_deep_folder_pins(sub, options, &mut pins, flattened_deep_folders);
                }
            }
        }
    }

    let title = if folder.title.trim().is_empty() {
        "Untitled".to_owned()
    } else {
        folder.title.trim().to_owned()
    };

    ColdFolderRestoreSpec {
        title,
        kind: FolderKind::Pinned,
        collapsed: options.default_collapsed,
        pins,
        child_folders,
    }
}

fn flatten_deep_folder_pins(
    folder: &NetscapeFolder,
    options: &NetscapeParseOptions,
    out_pins: &mut Vec<ColdPinSpec>,
    flattened_deep_folders: &mut usize,
) {
    *flattened_deep_folders += 1;
    for child in &folder.children {
        match child {
            NetscapeNode::Bookmark(link) => {
                if let Some(pin) = link_to_cold_pin(link, options) {
                    out_pins.push(pin);
                }
            }
            NetscapeNode::Folder(sub) => {
                flatten_deep_folder_pins(sub, options, out_pins, flattened_deep_folders);
            }
        }
    }
}

fn unwrap_root_browser_containers(nodes: Vec<NetscapeNode>) -> Vec<NetscapeNode> {
    let mut out = Vec::new();
    for node in nodes {
        match node {
            NetscapeNode::Folder(folder) if is_browser_root_container(&folder) => {
                out.extend(folder.children);
            }
            other => out.push(other),
        }
    }
    out
}

fn is_browser_root_container(folder: &NetscapeFolder) -> bool {
    if folder.personal_toolbar_folder || folder.unfiled_bookmarks_folder {
        return true;
    }
    let lower = folder.title.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "bookmarks bar"
            | "bookmarks toolbar"
            | "bookmarks menu"
            | "other bookmarks"
            | "mobile bookmarks"
            | "favorites bar"
            | "favourites bar"
            | "speed dial"
    )
}

// ---------------------------------------------------------------------------
// Live BrowserState Pinned Folder Extraction for Export
// ---------------------------------------------------------------------------

/// Collect live depth-<=2 Pinned Folders and top-level Pins from [`BrowserState`]
/// for a given [`OrgScope`] in deterministic rail order for 1:1 Netscape HTML export.
#[must_use]
pub fn collect_pinned_folders_from_state(
    state: &BrowserState,
    scope: OrgScope,
) -> (Vec<ColdFolderRestoreSpec>, Vec<ColdPinSpec>) {
    // Find a window viewing `scope` if possible to use exact `visible_rail_entries` order,
    // or scan folders/pins by scanning windows in order.
    let mut root_folders: Vec<FolderId> = Vec::new();
    let mut top_level_pins: Vec<ColdPinSpec> = Vec::new();

    // Locate window matching scope.
    let matching_window = state.windows().into_iter().find(|w| match scope {
        OrgScope::Workspace(ws_id) => w.workspace_id == Some(ws_id),
        OrgScope::Window(win_id) => w.id == win_id,
    });

    if let Some(win) = matching_window
        && let Ok(entries) = state.visible_rail_entries(win.id)
    {
        for entry in entries {
            match entry {
                omasium_core::RailEntry::Pin(pin_id) => {
                    if let Some(pin) = state.pin(pin_id)
                        && pin.scope == scope
                        && pin.folder_id.is_none()
                    {
                        top_level_pins.push(ColdPinSpec {
                            title: pin.title.clone(),
                            home_url: pin.home_url.clone(),
                            current_url: if pin.has_drifted() {
                                Some(pin.current_url.clone())
                            } else {
                                None
                            },
                            profile_id: pin.profile_id,
                        });
                    }
                }
                omasium_core::RailEntry::Folder { folder_id, .. } => {
                    if let Some(folder) = state.folder(folder_id)
                        && folder.scope == scope
                        && folder.parent_folder_id.is_none()
                    {
                        root_folders.push(folder_id);
                    }
                }
                omasium_core::RailEntry::SplitPair(_) | omasium_core::RailEntry::Tab(_) => {}
            }
        }
    }

    let specs = root_folders
        .into_iter()
        .filter_map(|fid| folder_id_to_restore_spec(state, fid))
        .collect();
    (specs, top_level_pins)
}

fn folder_id_to_restore_spec(
    state: &BrowserState,
    folder_id: FolderId,
) -> Option<ColdFolderRestoreSpec> {
    let folder = state.folder(folder_id)?;
    let pins = folder
        .pins
        .iter()
        .filter_map(|&pid| state.pin(pid))
        .map(|pin| ColdPinSpec {
            title: pin.title.clone(),
            home_url: pin.home_url.clone(),
            current_url: if pin.has_drifted() {
                Some(pin.current_url.clone())
            } else {
                None
            },
            profile_id: pin.profile_id,
        })
        .collect();
    let child_folders = folder
        .child_folders
        .iter()
        .filter_map(|&cid| folder_id_to_restore_spec(state, cid))
        .collect();
    Some(ColdFolderRestoreSpec {
        title: folder.title.clone(),
        kind: folder.kind,
        collapsed: folder.collapsed,
        pins,
        child_folders,
    })
}

// ---------------------------------------------------------------------------
// Netscape Bookmark HTML Exporter (Deterministic + Escaped)
// ---------------------------------------------------------------------------

/// Export Saved bookmarks and/or Pinned Folders to a valid, deterministic
/// `<!DOCTYPE NETSCAPE-Bookmark-file-1>` HTML document.
#[must_use]
pub fn export_netscape_html(
    saved_bookmarks: &[SavedBookmark],
    pinned_folders: &[ColdFolderRestoreSpec],
    top_level_pins: &[ColdPinSpec],
    options: &NetscapeExportOptions,
) -> String {
    let has_saved = !saved_bookmarks.is_empty();
    let has_pinned = !pinned_folders.is_empty() || !top_level_pins.is_empty();

    let mut root_nodes: Vec<NetscapeNode> = Vec::new();

    if has_pinned && has_saved && options.group_pinned_and_saved {
        let mut pinned_children =
            build_pinned_nodes(pinned_folders, top_level_pins, options.exported_at_secs);
        let saved_children = build_saved_nodes(saved_bookmarks);
        root_nodes.push(NetscapeNode::Folder(NetscapeFolder {
            title: "Pinned Folders".to_owned(),
            add_date: Some(options.exported_at_secs),
            last_modified: Some(options.exported_at_secs),
            personal_toolbar_folder: true,
            unfiled_bookmarks_folder: false,
            description: None,
            children: std::mem::take(&mut pinned_children),
        }));
        root_nodes.push(NetscapeNode::Folder(NetscapeFolder {
            title: "Saved Bookmarks".to_owned(),
            add_date: Some(options.exported_at_secs),
            last_modified: Some(options.exported_at_secs),
            personal_toolbar_folder: false,
            unfiled_bookmarks_folder: false,
            description: None,
            children: saved_children,
        }));
    } else {
        if has_pinned {
            root_nodes.extend(build_pinned_nodes(
                pinned_folders,
                top_level_pins,
                options.exported_at_secs,
            ));
        }
        if has_saved {
            root_nodes.extend(build_saved_nodes(saved_bookmarks));
        }
    }

    render_netscape_document(&options.title, &root_nodes)
}

/// Export an arbitrary parsed [`NetscapeNode`] tree back to valid Netscape Bookmark HTML.
#[must_use]
pub fn render_netscape_document(title: &str, nodes: &[NetscapeNode]) -> String {
    let mut out = String::with_capacity(512 + nodes.len() * 128);
    let safe_title = escape_html_text(if title.trim().is_empty() {
        "Bookmarks"
    } else {
        title.trim()
    });

    out.push_str("<!DOCTYPE NETSCAPE-Bookmark-file-1>\n");
    out.push_str("<!-- This is an automatically generated file.\n");
    out.push_str("     It will be read and overwritten.\n");
    out.push_str("     DO NOT EDIT! -->\n");
    out.push_str("<META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\n");
    out.push_str("<TITLE>");
    out.push_str(&safe_title);
    out.push_str("</TITLE>\n");
    out.push_str("<H1>");
    out.push_str(&safe_title);
    out.push_str("</H1>\n");
    out.push_str("<DL><p>\n");
    for node in nodes {
        render_node(node, 1, &mut out);
    }
    out.push_str("</DL><p>\n");
    out
}

fn render_node(node: &NetscapeNode, indent_level: usize, out: &mut String) {
    let indent = "    ".repeat(indent_level);
    match node {
        NetscapeNode::Folder(folder) => {
            out.push_str(&indent);
            out.push_str("<DT><H3");
            if let Some(add_date) = folder.add_date {
                out.push_str(&format!(" ADD_DATE=\"{add_date}\""));
            }
            if let Some(last_mod) = folder.last_modified {
                out.push_str(&format!(" LAST_MODIFIED=\"{last_mod}\""));
            }
            if folder.personal_toolbar_folder {
                out.push_str(" PERSONAL_TOOLBAR_FOLDER=\"true\"");
            }
            if folder.unfiled_bookmarks_folder {
                out.push_str(" UNFILED_BOOKMARKS_FOLDER=\"true\"");
            }
            out.push('>');
            out.push_str(&escape_html_text(&folder.title));
            out.push_str("</H3>\n");
            if let Some(desc) = &folder.description
                && !desc.trim().is_empty()
            {
                out.push_str(&indent);
                out.push_str("<DD>");
                out.push_str(&escape_html_text(desc.trim()));
                out.push('\n');
            }
            out.push_str(&indent);
            out.push_str("<DL><p>\n");
            for child in &folder.children {
                render_node(child, indent_level + 1, out);
            }
            out.push_str(&indent);
            out.push_str("</DL><p>\n");
        }
        NetscapeNode::Bookmark(link) => {
            out.push_str(&indent);
            out.push_str("<DT><A HREF=\"");
            out.push_str(&escape_html_attr(&link.href));
            out.push('"');
            if let Some(add_date) = link.add_date {
                out.push_str(&format!(" ADD_DATE=\"{add_date}\""));
            }
            if let Some(last_mod) = link.last_modified {
                out.push_str(&format!(" LAST_MODIFIED=\"{last_mod}\""));
            }
            if !link.tags.is_empty() {
                out.push_str(" TAGS=\"");
                out.push_str(&escape_html_attr(&link.tags.join(",")));
                out.push('"');
            }
            if let Some(shortcut) = &link.shortcut_url
                && !shortcut.trim().is_empty()
            {
                out.push_str(" SHORTCUTURL=\"");
                out.push_str(&escape_html_attr(shortcut.trim()));
                out.push('"');
            }
            out.push('>');
            out.push_str(&escape_html_text(&link.title));
            out.push_str("</A>\n");
            if let Some(desc) = &link.description
                && !desc.trim().is_empty()
            {
                out.push_str(&indent);
                out.push_str("<DD>");
                out.push_str(&escape_html_text(desc.trim()));
                out.push('\n');
            }
        }
    }
}

fn build_pinned_nodes(
    pinned_folders: &[ColdFolderRestoreSpec],
    top_level_pins: &[ColdPinSpec],
    exported_at_secs: i64,
) -> Vec<NetscapeNode> {
    let mut nodes = Vec::new();
    for pin in top_level_pins {
        nodes.push(NetscapeNode::Bookmark(NetscapeLink {
            title: pin.title.clone(),
            href: pin.home_url.clone(),
            add_date: Some(exported_at_secs),
            last_modified: None,
            tags: Vec::new(),
            description: None,
            shortcut_url: None,
            icon_uri: None,
        }));
    }
    for folder in pinned_folders {
        nodes.push(cold_folder_to_netscape_node(folder, exported_at_secs));
    }
    nodes
}

fn cold_folder_to_netscape_node(
    spec: &ColdFolderRestoreSpec,
    exported_at_secs: i64,
) -> NetscapeNode {
    let mut children = Vec::new();
    for pin in &spec.pins {
        children.push(NetscapeNode::Bookmark(NetscapeLink {
            title: pin.title.clone(),
            href: pin.home_url.clone(),
            add_date: Some(exported_at_secs),
            last_modified: None,
            tags: Vec::new(),
            description: None,
            shortcut_url: None,
            icon_uri: None,
        }));
    }
    for sub in &spec.child_folders {
        children.push(cold_folder_to_netscape_node(sub, exported_at_secs));
    }
    NetscapeNode::Folder(NetscapeFolder {
        title: spec.title.clone(),
        add_date: Some(exported_at_secs),
        last_modified: Some(exported_at_secs),
        personal_toolbar_folder: false,
        unfiled_bookmarks_folder: false,
        description: None,
        children,
    })
}

fn build_saved_nodes(saved_bookmarks: &[SavedBookmark]) -> Vec<NetscapeNode> {
    // Deterministic ordering: sort by `(sort_key, created_at_ms, id)` without mutating input.
    let mut ordered: Vec<&SavedBookmark> = saved_bookmarks.iter().collect();
    ordered.sort_by(|a, b| {
        a.sort_key
            .cmp(&b.sort_key)
            .then_with(|| a.created_at_ms.cmp(&b.created_at_ms))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut root_children: Vec<NetscapeNode> = Vec::new();
    for bm in ordered {
        let segments: Vec<String> = if !bm.folder_path.is_empty() {
            bm.folder_path
                .iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        } else if !bm.path_tag.trim().is_empty() {
            bm.path_tag
                .split('/')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            Vec::new()
        };

        let add_date = bm.add_date_secs.or(Some(bm.created_at_ms / 1000));
        let link = NetscapeLink {
            title: bm.title.clone(),
            href: bm.url.clone(),
            add_date,
            last_modified: None,
            tags: bm.tags.clone(),
            description: bm.description.clone(),
            shortcut_url: None,
            icon_uri: None,
        };

        insert_into_folder_tree(&mut root_children, &segments, link);
    }
    root_children
}

fn insert_into_folder_tree(nodes: &mut Vec<NetscapeNode>, path: &[String], link: NetscapeLink) {
    let Some((first, rest)) = path.split_first() else {
        nodes.push(NetscapeNode::Bookmark(link));
        return;
    };

    if let Some(pos) = nodes.iter().position(|n| match n {
        NetscapeNode::Folder(f) => f.title == *first,
        NetscapeNode::Bookmark(_) => false,
    }) {
        if let NetscapeNode::Folder(folder) = &mut nodes[pos] {
            insert_into_folder_tree(&mut folder.children, rest, link);
        }
        return;
    }

    let mut folder = NetscapeFolder {
        title: first.clone(),
        add_date: link.add_date,
        last_modified: link.add_date,
        personal_toolbar_folder: false,
        unfiled_bookmarks_folder: false,
        description: None,
        children: Vec::new(),
    };
    insert_into_folder_tree(&mut folder.children, rest, link);
    nodes.push(NetscapeNode::Folder(folder));
}

// ---------------------------------------------------------------------------
// Dedicated Netscape Bookmark HTML Tokenizer & Tree Parser
// ---------------------------------------------------------------------------

struct RawParsedTree {
    document_title: Option<String>,
    nodes: Vec<NetscapeNode>,
}

#[derive(Debug)]
enum HtmlToken {
    StartTag {
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
    },
    EndTag {
        name: String,
    },
    Text(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveTextCapture {
    None,
    HeadingH3,
    Anchor,
    Description,
    DocTitle,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LastAttachTarget {
    None,
    PendingFolder,
    LastChild,
}

struct StackFrame {
    folder: Option<NetscapeFolder>,
    children: Vec<NetscapeNode>,
}

fn parse_raw_netscape_tree(html: &str) -> Result<RawParsedTree, LibraryError> {
    let input = html.strip_prefix('\u{FEFF}').unwrap_or(html);
    let tokens = tokenize_html(input);

    let has_doctype = input
        .to_ascii_lowercase()
        .contains("netscape-bookmark-file");
    let mut saw_dl = false;
    let mut saw_bookmark_tag = false;
    let mut root_dl_opened = false;
    let mut document_title: Option<String> = None;

    let mut stack: Vec<StackFrame> = vec![StackFrame {
        folder: None,
        children: Vec::new(),
    }];
    let mut pending_folder: Option<NetscapeFolder> = None;
    let mut last_target = LastAttachTarget::None;

    let mut capture = ActiveTextCapture::None;
    let mut capture_buf = String::new();
    let mut current_h3_attrs: Vec<(String, String)> = Vec::new();
    let mut current_a_attrs: Vec<(String, String)> = Vec::new();

    for token in tokens {
        match token {
            HtmlToken::Text(text) => {
                if capture != ActiveTextCapture::None {
                    capture_buf.push_str(&text);
                }
            }
            HtmlToken::StartTag {
                name,
                attrs,
                self_closing,
            } => {
                // Close any implicit open `<DD>`, `<H3>`, or `<A>` when a structural sibling starts.
                if matches!(
                    name.as_str(),
                    "dt" | "dl" | "hr" | "h3" | "a" | "dd" | "h1" | "title"
                ) {
                    finish_implicit_capture(
                        &mut capture,
                        &mut capture_buf,
                        &mut current_h3_attrs,
                        &mut current_a_attrs,
                        &mut stack,
                        &mut pending_folder,
                        &mut last_target,
                        &mut document_title,
                    );
                }

                match name.as_str() {
                    "dl" => {
                        saw_dl = true;
                        if let Some(folder) = pending_folder.take() {
                            stack.push(StackFrame {
                                folder: Some(folder),
                                children: Vec::new(),
                            });
                            root_dl_opened = true;
                        } else if !root_dl_opened {
                            root_dl_opened = true;
                        } else {
                            // Nested anonymous `<DL>` — push transparent frame so `</DL>` stays balanced.
                            stack.push(StackFrame {
                                folder: None,
                                children: Vec::new(),
                            });
                        }
                        last_target = LastAttachTarget::None;
                    }
                    "h3" => {
                        saw_bookmark_tag = true;
                        flush_pending_folder(&mut stack, &mut pending_folder);
                        current_h3_attrs = attrs;
                        capture_buf.clear();
                        capture = ActiveTextCapture::HeadingH3;
                        if self_closing {
                            finish_h3(
                                &mut capture_buf,
                                &mut current_h3_attrs,
                                &mut pending_folder,
                                &mut last_target,
                            );
                            capture = ActiveTextCapture::None;
                        }
                    }
                    "a" => {
                        saw_bookmark_tag = true;
                        flush_pending_folder(&mut stack, &mut pending_folder);
                        current_a_attrs = attrs;
                        capture_buf.clear();
                        capture = ActiveTextCapture::Anchor;
                        if self_closing {
                            finish_anchor(
                                &mut capture_buf,
                                &mut current_a_attrs,
                                &mut stack,
                                &mut last_target,
                            );
                            capture = ActiveTextCapture::None;
                        }
                    }
                    "dd" => {
                        capture_buf.clear();
                        capture = ActiveTextCapture::Description;
                    }
                    "title" | "h1" => {
                        if document_title.is_none() {
                            capture_buf.clear();
                            capture = ActiveTextCapture::DocTitle;
                        }
                    }
                    "hr" => {
                        flush_pending_folder(&mut stack, &mut pending_folder);
                        last_target = LastAttachTarget::None;
                    }
                    _ => {}
                }
            }
            HtmlToken::EndTag { name } => match name.as_str() {
                "h3" => {
                    if capture == ActiveTextCapture::HeadingH3 {
                        finish_h3(
                            &mut capture_buf,
                            &mut current_h3_attrs,
                            &mut pending_folder,
                            &mut last_target,
                        );
                        capture = ActiveTextCapture::None;
                    }
                }
                "a" => {
                    if capture == ActiveTextCapture::Anchor {
                        finish_anchor(
                            &mut capture_buf,
                            &mut current_a_attrs,
                            &mut stack,
                            &mut last_target,
                        );
                        capture = ActiveTextCapture::None;
                    }
                }
                "dd" => {
                    if capture == ActiveTextCapture::Description {
                        finish_description(
                            &mut capture_buf,
                            &mut stack,
                            &mut pending_folder,
                            last_target,
                        );
                        capture = ActiveTextCapture::None;
                    }
                }
                "title" | "h1" => {
                    if capture == ActiveTextCapture::DocTitle {
                        let t = decode_and_collapse(&capture_buf);
                        if !t.is_empty() {
                            document_title = Some(t);
                        }
                        capture_buf.clear();
                        capture = ActiveTextCapture::None;
                    }
                }
                "dl" => {
                    finish_implicit_capture(
                        &mut capture,
                        &mut capture_buf,
                        &mut current_h3_attrs,
                        &mut current_a_attrs,
                        &mut stack,
                        &mut pending_folder,
                        &mut last_target,
                        &mut document_title,
                    );
                    flush_pending_folder(&mut stack, &mut pending_folder);
                    if stack.len() > 1
                        && let Some(popped) = stack.pop()
                    {
                        attach_popped_frame(&mut stack, popped);
                    }
                    last_target = LastAttachTarget::None;
                }
                _ => {}
            },
        }
    }

    // Flush any remaining open captures / folders at EOF so truncated files never drop entries.
    finish_implicit_capture(
        &mut capture,
        &mut capture_buf,
        &mut current_h3_attrs,
        &mut current_a_attrs,
        &mut stack,
        &mut pending_folder,
        &mut last_target,
        &mut document_title,
    );
    flush_pending_folder(&mut stack, &mut pending_folder);
    while stack.len() > 1 {
        if let Some(popped) = stack.pop() {
            attach_popped_frame(&mut stack, popped);
        }
    }

    if !has_doctype && !saw_dl && !saw_bookmark_tag {
        return Err(LibraryError::InvalidBookmarkHtml {
            reason: "input does not contain Netscape bookmark markup (<DL>, <H3>, or <A>)"
                .to_owned(),
        });
    }

    let root_nodes = stack.pop().map(|f| f.children).unwrap_or_default();
    Ok(RawParsedTree {
        document_title,
        nodes: root_nodes,
    })
}

#[allow(clippy::too_many_arguments)]
fn finish_implicit_capture(
    capture: &mut ActiveTextCapture,
    capture_buf: &mut String,
    current_h3_attrs: &mut Vec<(String, String)>,
    current_a_attrs: &mut Vec<(String, String)>,
    stack: &mut [StackFrame],
    pending_folder: &mut Option<NetscapeFolder>,
    last_target: &mut LastAttachTarget,
    document_title: &mut Option<String>,
) {
    match *capture {
        ActiveTextCapture::None => {}
        ActiveTextCapture::HeadingH3 => {
            finish_h3(capture_buf, current_h3_attrs, pending_folder, last_target);
            *capture = ActiveTextCapture::None;
        }
        ActiveTextCapture::Anchor => {
            finish_anchor(capture_buf, current_a_attrs, stack, last_target);
            *capture = ActiveTextCapture::None;
        }
        ActiveTextCapture::Description => {
            finish_description(capture_buf, stack, pending_folder, *last_target);
            *capture = ActiveTextCapture::None;
        }
        ActiveTextCapture::DocTitle => {
            let t = decode_and_collapse(capture_buf);
            if !t.is_empty() && document_title.is_none() {
                *document_title = Some(t);
            }
            capture_buf.clear();
            *capture = ActiveTextCapture::None;
        }
    }
}

fn finish_h3(
    capture_buf: &mut String,
    attrs: &mut Vec<(String, String)>,
    pending_folder: &mut Option<NetscapeFolder>,
    last_target: &mut LastAttachTarget,
) {
    let title = decode_and_collapse(capture_buf);
    capture_buf.clear();
    let add_date = get_attr_i64(attrs, "add_date");
    let last_modified = get_attr_i64(attrs, "last_modified");
    let personal_toolbar_folder = get_attr_bool(attrs, "personal_toolbar_folder");
    let unfiled_bookmarks_folder = get_attr_bool(attrs, "unfiled_bookmarks_folder");
    attrs.clear();

    *pending_folder = Some(NetscapeFolder {
        title,
        add_date,
        last_modified,
        personal_toolbar_folder,
        unfiled_bookmarks_folder,
        description: None,
        children: Vec::new(),
    });
    *last_target = LastAttachTarget::PendingFolder;
}

fn finish_anchor(
    capture_buf: &mut String,
    attrs: &mut Vec<(String, String)>,
    stack: &mut [StackFrame],
    last_target: &mut LastAttachTarget,
) {
    let title = decode_and_collapse(capture_buf);
    capture_buf.clear();
    let href = get_attr(attrs, "href")
        .map(decode_html_entities)
        .unwrap_or_default();
    let add_date = get_attr_i64(attrs, "add_date");
    let last_modified = get_attr_i64(attrs, "last_modified");
    let shortcut_url = get_attr(attrs, "shortcuturl")
        .or_else(|| get_attr(attrs, "nickname"))
        .map(decode_html_entities)
        .filter(|s| !s.trim().is_empty());
    let icon_uri = get_attr(attrs, "icon_uri")
        .map(decode_html_entities)
        .filter(|s| !s.trim().is_empty());
    let description = get_attr(attrs, "description")
        .map(decode_html_entities)
        .filter(|s| !s.trim().is_empty());
    let tags = parse_tags_attr(get_attr(attrs, "tags"));
    attrs.clear();

    if let Some(frame) = stack.last_mut() {
        frame.children.push(NetscapeNode::Bookmark(NetscapeLink {
            title,
            href,
            add_date,
            last_modified,
            tags,
            description,
            shortcut_url,
            icon_uri,
        }));
        *last_target = LastAttachTarget::LastChild;
    }
}

fn finish_description(
    capture_buf: &mut String,
    stack: &mut [StackFrame],
    pending_folder: &mut Option<NetscapeFolder>,
    last_target: LastAttachTarget,
) {
    let desc = decode_and_collapse(capture_buf);
    capture_buf.clear();
    if desc.is_empty() {
        return;
    }
    match last_target {
        LastAttachTarget::PendingFolder => {
            if let Some(folder) = pending_folder.as_mut() {
                folder.description = Some(desc);
            }
        }
        LastAttachTarget::LastChild => {
            if let Some(frame) = stack.last_mut()
                && let Some(last) = frame.children.last_mut()
            {
                match last {
                    NetscapeNode::Bookmark(link) => {
                        if link.description.is_none() {
                            link.description = Some(desc);
                        }
                    }
                    NetscapeNode::Folder(folder) => {
                        if folder.description.is_none() {
                            folder.description = Some(desc);
                        }
                    }
                }
            }
        }
        LastAttachTarget::None => {}
    }
}

fn flush_pending_folder(stack: &mut [StackFrame], pending_folder: &mut Option<NetscapeFolder>) {
    if let Some(folder) = pending_folder.take()
        && let Some(frame) = stack.last_mut()
    {
        frame.children.push(NetscapeNode::Folder(folder));
    }
}

fn attach_popped_frame(stack: &mut [StackFrame], popped: StackFrame) {
    let Some(parent) = stack.last_mut() else {
        return;
    };
    match popped.folder {
        Some(mut folder) => {
            folder.children = popped.children;
            parent.children.push(NetscapeNode::Folder(folder));
        }
        None => {
            parent.children.extend(popped.children);
        }
    }
}

fn get_attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

fn get_attr_i64(attrs: &[(String, String)], key: &str) -> Option<i64> {
    get_attr(attrs, key)?.trim().parse::<i64>().ok()
}

fn get_attr_bool(attrs: &[(String, String)], key: &str) -> bool {
    get_attr(attrs, key).is_some_and(|v| {
        let t = v.trim();
        t.eq_ignore_ascii_case("true") || t == "1"
    })
}

fn parse_tags_attr(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let decoded = decode_html_entities(raw);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for part in decoded.split(',') {
        let tag = part.trim().to_ascii_lowercase();
        if !tag.is_empty() && seen.insert(tag.clone()) {
            out.push(tag);
        }
    }
    out
}

fn decode_and_collapse(raw: &str) -> String {
    let decoded = decode_html_entities(raw);
    let mut out = String::with_capacity(decoded.len());
    let mut prev_ws = false;
    for ch in decoded.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

fn tokenize_html(input: &str) -> Vec<HtmlToken> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut tokens = Vec::new();

    while i < len {
        if bytes[i] == b'<' {
            // Comment `<!-- ... -->`
            if input[i..].starts_with("<!--") {
                if let Some(end_rel) = input[i + 4..].find("-->") {
                    i = i + 4 + end_rel + 3;
                } else {
                    break;
                }
                continue;
            }
            // Declaration `<!DOCTYPE ...>` or `<? ... ?>`
            if i + 1 < len && (bytes[i + 1] == b'!' || bytes[i + 1] == b'?') {
                if let Some(end_rel) = input[i + 2..].find('>') {
                    i = i + 2 + end_rel + 1;
                } else {
                    break;
                }
                continue;
            }

            // Parse start or end tag, respecting quoted attribute values containing `>`.
            if let Some((tag_token, next_pos)) = parse_tag(input, i) {
                tokens.push(tag_token);
                i = next_pos;
                continue;
            }

            // Stray `<` literal in text.
            tokens.push(HtmlToken::Text("<".to_owned()));
            i += 1;
        } else {
            let start = i;
            while i < len && bytes[i] != b'<' {
                i += 1;
            }
            tokens.push(HtmlToken::Text(input[start..i].to_owned()));
        }
    }

    tokens
}

fn parse_tag(input: &str, start: usize) -> Option<(HtmlToken, usize)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = start + 1;
    while i < len && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= len {
        return None;
    }

    let is_end = bytes[i] == b'/';
    if is_end {
        i += 1;
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
    }

    let name_start = i;
    while i < len
        && !bytes[i].is_ascii_whitespace()
        && bytes[i] != b'>'
        && bytes[i] != b'/'
        && bytes[i] != b'<'
    {
        i += 1;
    }
    if i == name_start {
        return None;
    }
    let name = input[name_start..i].to_ascii_lowercase();

    if is_end {
        while i < len && bytes[i] != b'>' {
            i += 1;
        }
        let next = if i < len { i + 1 } else { len };
        return Some((HtmlToken::EndTag { name }, next));
    }

    let mut attrs = Vec::new();
    let mut self_closing = false;

    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        if bytes[i] == b'>' {
            return Some((
                HtmlToken::StartTag {
                    name,
                    attrs,
                    self_closing,
                },
                i + 1,
            ));
        }
        if bytes[i] == b'/' {
            self_closing = true;
            i += 1;
            continue;
        }

        // Attribute name
        let key_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if i == key_start {
            i += 1;
            continue;
        }
        let key = input[key_start..i].to_ascii_lowercase();

        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        let val = if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let val_start = i;
                while i < len && bytes[i] != quote {
                    i += 1;
                }
                let v = input[val_start..i].to_owned();
                if i < len {
                    i += 1;
                }
                v
            } else {
                let val_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                input[val_start..i].to_owned()
            }
        } else {
            String::new()
        };

        attrs.push((key, val));
    }

    Some((
        HtmlToken::StartTag {
            name,
            attrs,
            self_closing,
        },
        len,
    ))
}

/// Escape text content for Netscape Bookmark HTML (`&`, `<`, `>`).
#[must_use]
pub fn escape_html_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Escape an HTML attribute value (`&`, `<`, `>`, `"`, `'`).
#[must_use]
pub fn escape_html_attr(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Decode standard named and numeric HTML character references (`&amp;`, `&#39;`, `&#x1F4CC;`, etc.).
#[must_use]
pub fn decode_html_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;

    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx + 1..];
        if let Some(semi_idx) = after_amp.find(';')
            && semi_idx > 0
            && semi_idx <= 16
        {
            let entity = &after_amp[..semi_idx];
            if let Some(decoded) = decode_single_entity(entity) {
                out.push_str(&decoded);
                rest = &after_amp[semi_idx + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<String> {
    if let Some(num) = entity.strip_prefix('#') {
        let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            num.parse::<u32>().ok()?
        };
        return char::from_u32(code).map(|c| c.to_string());
    }
    match entity {
        "amp" => Some("&".to_owned()),
        "lt" => Some("<".to_owned()),
        "gt" => Some(">".to_owned()),
        "quot" => Some("\"".to_owned()),
        "apos" => Some("'".to_owned()),
        "nbsp" => Some("\u{00A0}".to_owned()),
        "mdash" => Some("\u{2014}".to_owned()),
        "ndash" => Some("\u{2013}".to_owned()),
        "hellip" => Some("\u{2026}".to_owned()),
        "middot" => Some("\u{00B7}".to_owned()),
        "copy" => Some("\u{00A9}".to_owned()),
        _ => None,
    }
}

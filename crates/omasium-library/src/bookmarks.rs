//! Flat path-tagged Saved Bookmarks persisted and searchable via `omasium-store`
//! (`BWB-1523`, `BWB-1524`, `BWB-1525`, `docs/organization.md`, `docs/right-panel.md`).

use crate::error::LibraryError;
use crate::netscape::{
    NetscapeExportOptions, NetscapeParseOptions, ParsedNetscapeBookmarks, SkippedBookmark,
    export_netscape_html, parse_netscape_html,
};
use crate::url::{canonicalize_url, clean_url, normalize_path_tag_str};
use omasium_core::{ColdFolderRestoreSpec, ColdPinSpec, ProfileId, Ulid, UlidGenerator};
use omasium_store::{BookmarkRecord, Store};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Flattened path-tagged Saved Bookmark (`Ctrl+D` / Right Panel `Saved` tab).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedBookmark {
    pub id: Ulid,
    pub profile_id: ProfileId,
    pub url: String,
    pub canonical_url: String,
    pub title: String,
    /// Canonical flattened path tag (e.g. `"dev/wayland"`, `"rust/gpui"`), empty if uncategorized.
    pub path_tag: String,
    /// Optional extra flat tags (e.g. Firefox `TAGS="linux,compositor"`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Preserved folder path segments for lossless 1:1 Netscape HTML export.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folder_path: Vec<String>,
    pub sort_key: String,
    pub created_at_ms: i64,
    /// Optional Netscape `ADD_DATE` timestamp in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_date_secs: Option<i64>,
    /// Optional `<DD>` bookmark description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl SavedBookmark {
    /// Convert a [`BookmarkRecord`] loaded from `omasium-store` into a [`SavedBookmark`].
    #[must_use]
    pub fn from_record(rec: &BookmarkRecord) -> Self {
        let (path_tag, tags) = decode_path_tags(&rec.path_tags);
        let folder_path = if path_tag.is_empty() {
            Vec::new()
        } else {
            path_tag.split('/').map(str::to_owned).collect()
        };
        Self {
            id: rec.id,
            profile_id: rec.profile_id,
            url: rec.url.clone(),
            canonical_url: rec.canonical_url.clone(),
            title: rec.title.clone(),
            path_tag,
            tags,
            folder_path,
            sort_key: rec.sort_key.clone(),
            created_at_ms: rec.created_at_ms,
            add_date_secs: Some(rec.created_at_ms / 1000),
            description: None,
        }
    }

    /// Encode this bookmark into a sync-ready [`BookmarkRecord`] for `omasium-store`.
    #[must_use]
    pub fn to_record(&self, hlc_ts: omasium_store::HlcTimestamp) -> BookmarkRecord {
        BookmarkRecord {
            id: self.id,
            profile_id: self.profile_id,
            url: self.url.clone(),
            canonical_url: self.canonical_url.clone(),
            title: self.title.clone(),
            path_tags: encode_path_tags(&self.path_tag, &self.tags),
            sort_key: self.sort_key.clone(),
            created_at_ms: self.created_at_ms,
            hlc_ts,
            deleted_at: None,
        }
    }
}

/// Encode `path_tag` + optional extra `tags` into `BookmarkRecord.path_tags`.
///
/// When `tags` is empty, returns `path_tag` verbatim (e.g. `"dev/wayland"`).
/// Extra flat tags are prefixed with `#` so round-trip decoding distinguishes
/// path hierarchy chips from flat tags cleanly.
#[must_use]
pub fn encode_path_tags(path_tag: &str, tags: &[String]) -> String {
    let mut parts = Vec::new();
    let trimmed_path = path_tag.trim();
    if !trimmed_path.is_empty() {
        parts.push(trimmed_path.to_owned());
    }
    let mut seen = BTreeSet::new();
    for t in tags {
        let clean = t.trim().trim_start_matches('#').to_ascii_lowercase();
        if !clean.is_empty() && seen.insert(clean.clone()) {
            parts.push(format!("#{clean}"));
        }
    }
    parts.join(", ")
}

/// Decode `BookmarkRecord.path_tags` into `(path_tag, extra_tags)`.
#[must_use]
pub fn decode_path_tags(raw: &str) -> (String, Vec<String>) {
    let mut path_tag = String::new();
    let mut tags = Vec::new();
    let mut seen = BTreeSet::new();

    for piece in raw.split(',') {
        let trimmed = piece.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(tag_body) = trimmed.strip_prefix('#') {
            let clean = tag_body.trim().to_ascii_lowercase();
            if !clean.is_empty() && seen.insert(clean.clone()) {
                tags.push(clean);
            }
        } else if path_tag.is_empty() {
            path_tag = normalize_path_tag_str(trimmed);
        } else {
            let clean = trimmed.to_ascii_lowercase();
            if seen.insert(clean.clone()) {
                tags.push(clean);
            }
        }
    }
    (path_tag, tags)
}

/// Input parameters for saving a flat bookmark (`Ctrl+D` / `omasium bookmark add`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddBookmarkInput {
    pub profile_id: ProfileId,
    pub url: String,
    pub title: String,
    /// Optional slash-separated path tag (e.g. `"dev/wayland"` or `"rust/gpui"`).
    pub path: Option<String>,
    /// Optional flat tags.
    pub tags: Vec<String>,
    pub strip_tracking_params: bool,
    pub created_at_ms: i64,
    /// When `true`, saving from a Private window requires `explicit_private_consent = true`.
    pub is_private: bool,
    pub explicit_private_consent: bool,
    /// When `true` (default), updating an existing bookmark with the same `(profile_id, canonical_url)`
    /// preserves its ULID rather than creating a duplicate row.
    pub deduplicate_by_url: bool,
}

impl AddBookmarkInput {
    /// Construct a standard non-private bookmark save input.
    #[must_use]
    pub fn new(
        profile_id: ProfileId,
        url: impl Into<String>,
        title: impl Into<String>,
        created_at_ms: i64,
    ) -> Self {
        Self {
            profile_id,
            url: url.into(),
            title: title.into(),
            path: None,
            tags: Vec::new(),
            strip_tracking_params: true,
            created_at_ms,
            is_private: false,
            explicit_private_consent: false,
            deduplicate_by_url: true,
        }
    }
}

/// Result of `Ctrl+D` toggle (`bookmark.toggle`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BookmarkToggleOutcome {
    Saved(Box<SavedBookmark>),
    Removed(Ulid),
}

/// Filter applied when listing or searching Saved Bookmarks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BookmarkFilter {
    pub profile_id: Option<ProfileId>,
    /// Matches exact path tag or any descendant (`"dev"` matches `"dev"` and `"dev/wayland"`).
    pub path_prefix: Option<String>,
    /// Matches either a flat tag or a path segment.
    pub tag: Option<String>,
}

impl BookmarkFilter {
    #[must_use]
    pub fn matches(&self, bm: &SavedBookmark) -> bool {
        if let Some(pid) = self.profile_id
            && bm.profile_id != pid
        {
            return false;
        }
        if let Some(prefix) = &self.path_prefix {
            let norm_prefix = normalize_path_tag_str(prefix);
            if !norm_prefix.is_empty() {
                let exact = bm.path_tag == norm_prefix;
                let descendant = bm
                    .path_tag
                    .strip_prefix(&norm_prefix)
                    .is_some_and(|rest| rest.starts_with('/'));
                if !exact && !descendant {
                    return false;
                }
            }
        }
        if let Some(tag) = &self.tag {
            let norm_tag = tag.trim().trim_start_matches('#').to_ascii_lowercase();
            if !norm_tag.is_empty() {
                let in_tags = bm.tags.iter().any(|t| t.eq_ignore_ascii_case(&norm_tag));
                let in_path = bm
                    .path_tag
                    .split('/')
                    .any(|seg| seg.eq_ignore_ascii_case(&norm_tag));
                if !in_tags && !in_path {
                    return false;
                }
            }
        }
        true
    }
}

/// Ranked bookmark search hit returned for `Ctrl+K` and Right Panel `Saved` search.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkSearchHit {
    pub bookmark: SavedBookmark,
    pub score: u32,
}

/// Outcome of importing Netscape Bookmark HTML and persisting into `omasium-store`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetscapeImportOutcome {
    pub parsed: ParsedNetscapeBookmarks,
    pub persisted_bookmarks: Vec<SavedBookmark>,
    pub inserted_count: usize,
    pub updated_count: usize,
    pub skipped: Vec<SkippedBookmark>,
}

/// Manager for flat path-tagged Saved Bookmarks backed by `omasium-store`.
#[derive(Clone, Debug)]
pub struct BookmarkLibrary {
    ulids: UlidGenerator,
}

impl Default for BookmarkLibrary {
    fn default() -> Self {
        Self::new()
    }
}

impl BookmarkLibrary {
    #[must_use]
    pub fn new() -> Self {
        Self {
            ulids: UlidGenerator::with_seed(runtime_ulid_seed()),
        }
    }

    /// Construct with a deterministic ULID seed for repeatable headless tests.
    #[must_use]
    pub fn with_seed(seed: u64) -> Self {
        Self {
            ulids: UlidGenerator::with_seed(seed),
        }
    }

    /// Save (or deduplicate-update) a flat bookmark in `omasium-store`.
    pub fn add_bookmark(
        &mut self,
        store: &mut Store,
        input: AddBookmarkInput,
    ) -> Result<SavedBookmark, LibraryError> {
        if input.is_private && !input.explicit_private_consent {
            return Err(LibraryError::PrivateWriteRequiresConsent);
        }

        let cleaned_url = clean_url(&input.url, input.strip_tracking_params)?;
        let canonical = canonicalize_url(&cleaned_url)?;
        let title = if input.title.trim().is_empty() {
            cleaned_url.clone()
        } else {
            input.title.trim().to_owned()
        };

        let path_tag = input
            .path
            .as_deref()
            .map(normalize_path_tag_str)
            .unwrap_or_default();
        let folder_path = if path_tag.is_empty() {
            Vec::new()
        } else {
            path_tag.split('/').map(str::to_owned).collect()
        };

        let mut seen_tags = BTreeSet::new();
        let mut tags = Vec::new();
        for t in input.tags {
            let clean = t.trim().trim_start_matches('#').to_ascii_lowercase();
            if !clean.is_empty() && seen_tags.insert(clean.clone()) {
                tags.push(clean);
            }
        }

        let existing_all = store.list_bookmarks()?;
        let existing_match = if input.deduplicate_by_url {
            existing_all
                .iter()
                .find(|b| b.profile_id == input.profile_id && b.canonical_url == canonical)
        } else {
            None
        };

        let wall_ms_u64 = u64::try_from(input.created_at_ms).unwrap_or(0);
        let (id, sort_key, created_at_ms) = if let Some(prev) = existing_match {
            (prev.id, prev.sort_key.clone(), prev.created_at_ms)
        } else {
            let next_idx = existing_all.len();
            (
                self.ulids.generate(wall_ms_u64),
                format!("{next_idx:08}"),
                input.created_at_ms,
            )
        };

        let saved = SavedBookmark {
            id,
            profile_id: input.profile_id,
            url: cleaned_url,
            canonical_url: canonical,
            title,
            path_tag,
            tags,
            folder_path,
            sort_key,
            created_at_ms,
            add_date_secs: Some(created_at_ms / 1000),
            description: None,
        };

        let hlc = store.next_hlc(wall_ms_u64);
        store.upsert_bookmark(&saved.to_record(hlc))?;
        Ok(saved)
    }

    /// Toggle bookmark state for `(profile_id, url)` (`Ctrl+D` / `bookmark.toggle`).
    pub fn toggle_bookmark(
        &mut self,
        store: &mut Store,
        input: AddBookmarkInput,
    ) -> Result<BookmarkToggleOutcome, LibraryError> {
        if input.is_private && !input.explicit_private_consent {
            return Err(LibraryError::PrivateWriteRequiresConsent);
        }
        let cleaned = clean_url(&input.url, input.strip_tracking_params)?;
        let canonical = canonicalize_url(&cleaned)?;
        let wall_ms_u64 = u64::try_from(input.created_at_ms).unwrap_or(0);

        if let Some(existing) = store
            .list_bookmarks()?
            .into_iter()
            .find(|b| b.profile_id == input.profile_id && b.canonical_url == canonical)
        {
            store.soft_delete_bookmark(existing.id, wall_ms_u64)?;
            return Ok(BookmarkToggleOutcome::Removed(existing.id));
        }

        let saved = self.add_bookmark(store, input)?;
        Ok(BookmarkToggleOutcome::Saved(Box::new(saved)))
    }

    /// Fetch a single active bookmark by ULID.
    pub fn get_bookmark(
        &self,
        store: &Store,
        id: Ulid,
    ) -> Result<Option<SavedBookmark>, LibraryError> {
        Ok(store
            .list_bookmarks()?
            .into_iter()
            .find(|b| b.id == id)
            .map(|r| SavedBookmark::from_record(&r)))
    }

    /// Look up an active bookmark by canonicalized URL within `profile_id`.
    pub fn find_by_url(
        &self,
        store: &Store,
        profile_id: ProfileId,
        raw_url: &str,
    ) -> Result<Option<SavedBookmark>, LibraryError> {
        let canonical = canonicalize_url(raw_url)?;
        Ok(store
            .list_bookmarks()?
            .into_iter()
            .find(|b| b.profile_id == profile_id && b.canonical_url == canonical)
            .map(|r| SavedBookmark::from_record(&r)))
    }

    /// List Saved Bookmarks matching `filter` in deterministic `sort_key` order.
    pub fn list_bookmarks(
        &self,
        store: &Store,
        filter: &BookmarkFilter,
    ) -> Result<Vec<SavedBookmark>, LibraryError> {
        Ok(store
            .list_bookmarks()?
            .into_iter()
            .map(|r| SavedBookmark::from_record(&r))
            .filter(|bm| filter.matches(bm))
            .collect())
    }

    /// Search Saved Bookmarks across title, URL, path tags, and flat tags with
    /// deterministic relevance ranking.
    pub fn search_bookmarks(
        &self,
        store: &Store,
        query: &str,
        filter: &BookmarkFilter,
        limit: usize,
    ) -> Result<Vec<BookmarkSearchHit>, LibraryError> {
        let tokens: Vec<String> = query
            .split_whitespace()
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();

        let candidates = self.list_bookmarks(store, filter)?;
        if tokens.is_empty() {
            return Ok(candidates
                .into_iter()
                .take(limit)
                .map(|bookmark| BookmarkSearchHit { bookmark, score: 1 })
                .collect());
        }

        let mut hits = Vec::new();
        for bm in candidates {
            if let Some(score) = score_bookmark(&bm, &tokens) {
                hits.push(BookmarkSearchHit {
                    bookmark: bm,
                    score,
                });
            }
        }

        hits.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.bookmark.sort_key.cmp(&b.bookmark.sort_key))
                .then_with(|| a.bookmark.id.cmp(&b.bookmark.id))
        });
        hits.truncate(limit);
        Ok(hits)
    }

    /// Soft-delete a bookmark via HLC tombstone.
    pub fn remove_bookmark(
        &self,
        store: &mut Store,
        id: Ulid,
        now_wall_ms: u64,
    ) -> Result<bool, LibraryError> {
        Ok(store.soft_delete_bookmark(id, now_wall_ms)?)
    }

    /// Parse Netscape Bookmark HTML and persist every valid flattened path-tagged
    /// bookmark cleanly into `omasium-store` (deduplicating by `(profile_id, canonical_url)`
    /// while preserving original folder paths and depth-<=2 [`ColdFolderRestoreSpec`] clusters).
    pub fn import_netscape_html(
        &mut self,
        store: &mut Store,
        html: &str,
        options: &NetscapeParseOptions,
    ) -> Result<NetscapeImportOutcome, LibraryError> {
        let parsed = parse_netscape_html(html, options, &mut self.ulids)?;
        Self::merge_prepared(store, parsed, options)
    }

    pub fn merge_prepared(
        store: &mut Store,
        parsed: ParsedNetscapeBookmarks,
        options: &NetscapeParseOptions,
    ) -> Result<NetscapeImportOutcome, LibraryError> {
        if parsed
            .saved_bookmarks
            .iter()
            .any(|b| b.profile_id != options.profile_id)
        {
            return Err(LibraryError::InvalidBookmarkHtml {
                reason: "Destination profile changed".into(),
            });
        }
        let mut batch = Vec::with_capacity(parsed.saved_bookmarks.len());
        let existing_records = store.list_bookmarks()?;

        let mut by_canon: BTreeMap<String, BookmarkRecord> = existing_records
            .iter()
            .filter(|r| r.profile_id == options.profile_id)
            .map(|r| (r.canonical_url.clone(), r.clone()))
            .collect();

        let mut next_sort_idx = existing_records.len();
        let mut persisted_bookmarks = Vec::with_capacity(parsed.saved_bookmarks.len());
        let mut inserted_count = 0usize;
        let mut updated_count = 0usize;

        for bm in &parsed.saved_bookmarks {
            let mut to_save = bm.clone();
            if let Some(prev) = by_canon.get(&to_save.canonical_url) {
                to_save.id = prev.id;
                to_save.sort_key = prev.sort_key.clone();
                if to_save.path_tag.is_empty() && !prev.path_tags.is_empty() {
                    let (prev_path, prev_tags) = decode_path_tags(&prev.path_tags);
                    to_save.path_tag = prev_path;
                    if to_save.tags.is_empty() {
                        to_save.tags = prev_tags;
                    }
                }
                updated_count += 1;
            } else {
                to_save.sort_key = format!("{next_sort_idx:08}");
                next_sort_idx += 1;
                inserted_count += 1;
            }

            let hlc = store.next_hlc(options.now_wall_ms);
            let rec = to_save.to_record(hlc);
            batch.push(rec.clone());
            by_canon.insert(to_save.canonical_url.clone(), rec);
            persisted_bookmarks.push(to_save);
        }

        store.upsert_bookmark_batch(&batch)?;
        let skipped = parsed.skipped.clone();
        Ok(NetscapeImportOutcome {
            parsed,
            persisted_bookmarks,
            inserted_count,
            updated_count,
            skipped,
        })
    }

    /// Export Saved Bookmarks stored in `omasium-store` (optionally combined with
    /// live Pinned Folders and top-level Pins) to valid Netscape Bookmark HTML.
    pub fn export_netscape_html(
        &self,
        store: &Store,
        filter: &BookmarkFilter,
        pinned_folders: &[ColdFolderRestoreSpec],
        top_level_pins: &[ColdPinSpec],
        options: &NetscapeExportOptions,
    ) -> Result<String, LibraryError> {
        let saved = self.list_bookmarks(store, filter)?;
        Ok(export_netscape_html(
            &saved,
            pinned_folders,
            top_level_pins,
            options,
        ))
    }
}

fn score_bookmark(bm: &SavedBookmark, tokens: &[String]) -> Option<u32> {
    let title_l = bm.title.to_ascii_lowercase();
    let url_l = bm.url.to_ascii_lowercase();
    let canon_l = bm.canonical_url.to_ascii_lowercase();
    let path_l = bm.path_tag.to_ascii_lowercase();
    let tags_l: Vec<String> = bm.tags.iter().map(|t| t.to_ascii_lowercase()).collect();

    let mut total = 0u32;
    for tok in tokens {
        let mut best_tok = 0u32;
        if title_l == *tok {
            best_tok = best_tok.max(120);
        } else if title_l.starts_with(tok) {
            best_tok = best_tok.max(90);
        } else if title_l.contains(tok) {
            best_tok = best_tok.max(60);
        }

        if path_l == *tok {
            best_tok = best_tok.max(110);
        } else if path_l.split('/').any(|seg| seg == tok) {
            best_tok = best_tok.max(85);
        } else if path_l.contains(tok) {
            best_tok = best_tok.max(55);
        }

        if tags_l.iter().any(|t| t == tok) {
            best_tok = best_tok.max(95);
        } else if tags_l.iter().any(|t| t.contains(tok)) {
            best_tok = best_tok.max(50);
        }

        if canon_l.contains(tok) || url_l.contains(tok) {
            best_tok = best_tok.max(40);
        }

        if best_tok == 0 {
            return None;
        }
        total += best_tok;
    }
    Some(total)
}

fn runtime_ulid_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x0A51_0001);
    nanos ^ (u64::from(std::process::id()) << 32)
}

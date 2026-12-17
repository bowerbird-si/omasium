//! Plain-text local Reading List manager (`.md` + YAML frontmatter + SQLite FTS5)
//! (`docs/reader.md` §2 & §5).
//!
//! - Writes canonical UTF-8 Markdown with YAML frontmatter into configurable
//!   `reading_list.dir` using atomic temp-file writes and collision-safe slugged filenames.
//! - Enforces the Private-window explicit consent guard and strips workspace/profile
//!   metadata from Private-window frontmatter.
//! - Indexes articles into `omasium-store`'s `reading_list` + `reading_fts` tables for
//!   offline instant FTS5 search, status management (`unread` -> `reading` -> `archived`),
//!   reading-time reporting, and synchronized file + index deletion.

use crate::error::LibraryError;
use crate::url::{
    canonicalize_url, clean_url, estimate_reading_minutes, expand_tilde, extract_host, slugify,
};
use omasium_config::{ReadingListAssetsMode, ReadingListConfig};
use omasium_core::{Ulid, UlidGenerator};
use omasium_extract::{ExtractMode, ExtractOptions, ExtractResult, HeaderFormat, emit_markdown};
use omasium_store::{ReadingItemRecord, ReadingStatus, Store};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Parsed YAML frontmatter stored at the top of every Reading List `.md` file
/// (`docs/reader.md` §2 Stage 4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadingFrontmatter {
    /// Formatted as `rl_<ULID>`.
    pub id: String,
    pub title: String,
    pub url: String,
    pub canonical_url: String,
    pub site: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
    pub saved_at: String,
    pub status: ReadingStatus,
    pub reading_minutes: u32,
    pub words: u32,
    pub extraction: String,
    pub assets: ReadingListAssetsMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Omitted automatically when saved from a Private window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Omitted automatically when saved from a Private window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

/// Request metadata for saving an extracted article into the local Reading List.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveReadingRequest {
    pub url: String,
    pub title_override: Option<String>,
    pub tags: Vec<String>,
    pub saved_at_ms: i64,
    /// `true` when saving from a Private window; requires `explicit_private_consent = true`.
    pub is_private: bool,
    pub explicit_private_consent: bool,
    pub workspace_name: Option<String>,
    pub profile_name: Option<String>,
    pub assets_override: Option<ReadingListAssetsMode>,
}

impl SaveReadingRequest {
    /// Construct a standard non-private save request.
    #[must_use]
    pub fn new(url: impl Into<String>, saved_at_ms: i64) -> Self {
        Self {
            url: url.into(),
            title_override: None,
            tags: Vec::new(),
            saved_at_ms,
            is_private: false,
            explicit_private_consent: false,
            workspace_name: None,
            profile_name: None,
            assets_override: None,
        }
    }

    /// Construct a save request originating from a Private window.
    #[must_use]
    pub fn private_window(
        url: impl Into<String>,
        saved_at_ms: i64,
        explicit_private_consent: bool,
    ) -> Self {
        Self {
            url: url.into(),
            title_override: None,
            tags: Vec::new(),
            saved_at_ms,
            is_private: true,
            explicit_private_consent,
            workspace_name: None,
            profile_name: None,
            assets_override: None,
        }
    }
}

/// Reading List item summary including derived reading time and full disk path.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReadingListEntry {
    pub id: Ulid,
    pub url: String,
    pub canonical_url: String,
    pub title: String,
    pub site: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Filename relative to `reading_list.dir`.
    pub file_name: String,
    /// Full absolute/resolved `.md` file path on disk.
    pub file_path: PathBuf,
    pub content_sha256: String,
    pub status: ReadingStatus,
    pub scroll_pct: f32,
    pub word_count: u32,
    pub reading_minutes: u32,
    pub tags: Vec<String>,
    pub saved_at_ms: i64,
}

impl ReadingListEntry {
    #[must_use]
    fn from_record(dir: &Path, rec: &ReadingItemRecord) -> Self {
        let file_name = rec.file_path.clone();
        let file_path = dir.join(&file_name);
        Self {
            id: rec.id,
            url: rec.url.clone(),
            canonical_url: rec.canonical_url.clone(),
            title: rec.title.clone(),
            site: rec.site.clone(),
            author: rec.author.clone(),
            file_name,
            file_path,
            content_sha256: rec.content_sha256.clone(),
            status: rec.status,
            scroll_pct: rec.scroll_pct,
            word_count: rec.word_count,
            reading_minutes: estimate_reading_minutes(rec.word_count),
            tags: rec.tags.clone(),
            saved_at_ms: rec.saved_at_ms,
        }
    }
}

/// Full offline Reading List document loaded from disk.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReadingDocument {
    pub entry: ReadingListEntry,
    pub frontmatter: ReadingFrontmatter,
    pub body_markdown: String,
    pub raw_markdown: String,
}

/// Filter for listing local Reading List entries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadingListFilter {
    pub status: Option<ReadingStatus>,
    pub tag: Option<String>,
}

/// FTS5 search hit enriched with Reading List metadata.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReadingSearchHit {
    pub entry: ReadingListEntry,
    pub rank: f64,
}

/// Summary returned by [`ReadingListManager::reindex_from_disk`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReindexReport {
    pub indexed_files: usize,
    pub updated_files: usize,
    pub removed_missing_files: usize,
}

/// Local plain-text Reading List manager storing `.md` files with YAML frontmatter
/// in `reading_list.dir` and indexing them in `omasium-store`'s `reading_fts`.
#[derive(Clone, Debug)]
pub struct ReadingListManager {
    dir: PathBuf,
    config: ReadingListConfig,
    ulids: UlidGenerator,
}

impl ReadingListManager {
    /// Create a manager rooted at `dir` with `config`.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>, config: ReadingListConfig) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x0A51_0002);
        Self {
            dir: dir.into(),
            config,
            ulids: UlidGenerator::with_seed(nanos ^ (u64::from(std::process::id()) << 32)),
        }
    }

    /// Create a manager from `omasium-config`'s [`ReadingListConfig`], expanding `~/`.
    #[must_use]
    pub fn from_config(config: &ReadingListConfig) -> Self {
        Self::new(expand_tilde(&config.dir), config.clone())
    }

    /// Construct with a deterministic ULID seed for repeatable headless tests.
    #[must_use]
    pub fn with_seed(dir: impl Into<PathBuf>, config: ReadingListConfig, seed: u64) -> Self {
        Self {
            dir: dir.into(),
            config,
            ulids: UlidGenerator::with_seed(seed),
        }
    }

    /// Configured root directory for plain-text `.md` Reading List files.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Configured [`ReadingListConfig`].
    #[must_use]
    pub fn config(&self) -> &ReadingListConfig {
        &self.config
    }

    /// Extract HTML via `omasium-extract` and save directly to the local Reading List.
    pub fn save_html(
        &mut self,
        store: &mut Store,
        html: &str,
        extract_options: &ExtractOptions,
        req: SaveReadingRequest,
    ) -> Result<ReadingListEntry, LibraryError> {
        if req.is_private && !req.explicit_private_consent {
            return Err(LibraryError::PrivateWriteRequiresConsent);
        }
        let extracted = omasium_extract::extract_html(html, extract_options)?;
        self.save_extracted(store, &extracted, req)
    }

    /// Save an already-extracted [`ExtractResult`] as a plain UTF-8 `.md` file with
    /// YAML frontmatter and index it into `omasium-store`'s `reading_list` + `reading_fts`.
    pub fn save_extracted(
        &mut self,
        store: &mut Store,
        extracted: &ExtractResult,
        req: SaveReadingRequest,
    ) -> Result<ReadingListEntry, LibraryError> {
        if req.is_private && !req.explicit_private_consent {
            return Err(LibraryError::PrivateWriteRequiresConsent);
        }
        validate_filename_template(&self.config.filename)?;

        let raw_url = if !req.url.trim().is_empty() {
            req.url.as_str()
        } else if let Some(u) = extracted.document.metadata.url.as_deref() {
            u
        } else if let Some(u) = extracted.document.metadata.canonical_url.as_deref() {
            u
        } else {
            return Err(LibraryError::InvalidUrl {
                url: String::new(),
                reason: "reading list save requires a non-empty http/https URL".to_owned(),
            });
        };

        let cleaned_url = clean_url(raw_url, true)?;
        let canonical = extracted
            .document
            .metadata
            .canonical_url
            .as_deref()
            .and_then(|u| canonicalize_url(u).ok())
            .unwrap_or_else(|| {
                canonicalize_url(&cleaned_url).unwrap_or_else(|_| cleaned_url.clone())
            });

        let site = extracted
            .document
            .metadata
            .site
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| extract_host(&canonical));

        let title = req
            .title_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                extracted
                    .document
                    .metadata
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| {
                if !site.is_empty() {
                    site.clone()
                } else {
                    cleaned_url.clone()
                }
            });

        let assets_mode = req.assets_override.unwrap_or(self.config.assets);
        let raw_body = emit_markdown(&extracted.document, HeaderFormat::None);
        let body_markdown = match assets_mode {
            ReadingListAssetsMode::None => strip_markdown_images_to_alt(&raw_body),
            ReadingListAssetsMode::Local | ReadingListAssetsMode::Remote => raw_body,
        };

        let word_count = if extracted.report.word_count > 0 {
            u32::try_from(extracted.report.word_count).unwrap_or(u32::MAX)
        } else {
            u32::try_from(body_markdown.split_whitespace().count()).unwrap_or(u32::MAX)
        };
        let reading_minutes = estimate_reading_minutes(word_count);

        let mut tags = Vec::new();
        let mut seen = BTreeSet::new();
        for t in req.tags {
            let clean = t.trim().trim_start_matches('#').to_ascii_lowercase();
            if !clean.is_empty() && seen.insert(clean.clone()) {
                tags.push(clean);
            }
        }

        let wall_ms_u64 = u64::try_from(req.saved_at_ms).unwrap_or(0);
        let id = self.ulids.generate(wall_ms_u64);
        let date_str = format_utc_date(req.saved_at_ms);
        let saved_at_iso = format_utc_iso8601(req.saved_at_ms);

        let mode_str = match extracted.report.mode {
            ExtractMode::Article => "article",
            ExtractMode::Full => "full",
            ExtractMode::Selection => "selection",
        };
        let extraction = format!(
            "{mode_str} (adapter: {})",
            extracted.report.adapter.as_str()
        );

        // Strictly omit workspace and profile metadata when saving from a Private window (`docs/reader.md` §5).
        let (workspace, profile) = if req.is_private {
            (None, None)
        } else {
            (
                req.workspace_name.filter(|s| !s.trim().is_empty()),
                req.profile_name.filter(|s| !s.trim().is_empty()),
            )
        };

        let frontmatter = ReadingFrontmatter {
            id: format!("rl_{id}"),
            title: title.clone(),
            url: cleaned_url.clone(),
            canonical_url: canonical.clone(),
            site: site.clone(),
            author: extracted
                .document
                .metadata
                .author
                .clone()
                .filter(|s| !s.trim().is_empty()),
            published: extracted
                .document
                .metadata
                .published
                .clone()
                .filter(|s| !s.trim().is_empty()),
            saved_at: saved_at_iso,
            status: ReadingStatus::Unread,
            reading_minutes,
            words: word_count,
            extraction,
            assets: assets_mode,
            tags: tags.clone(),
            workspace,
            profile,
        };

        let mut full_content = serialize_frontmatter(&frontmatter);
        if !body_markdown.trim().is_empty() {
            full_content.push('\n');
            full_content.push_str(&body_markdown);
            if !full_content.ends_with('\n') {
                full_content.push('\n');
            }
        }

        let file_name = self.allocate_unique_filename(store, &date_str, &title, &site)?;
        let target_path = self.resolve_safe_path(&file_name)?;
        atomic_write_file(&self.dir, &target_path, &full_content)?;

        let content_sha256 = sha256_hex(full_content.as_bytes());
        let hlc_ts = store.next_hlc(wall_ms_u64);
        let record = ReadingItemRecord {
            id,
            url: cleaned_url,
            canonical_url: canonical,
            title,
            site,
            author: frontmatter.author,
            file_path: file_name,
            content_sha256,
            status: ReadingStatus::Unread,
            scroll_pct: 0.0,
            word_count,
            tags,
            saved_at_ms: req.saved_at_ms,
            hlc_ts,
            deleted_at: None,
        };

        store.upsert_reading_item(&record, &body_markdown)?;
        Ok(ReadingListEntry::from_record(&self.dir, &record))
    }

    /// List Reading List items filtered by optional status (`unread`, `reading`, `archived`)
    /// and/or tag, sorted newest-first with word count & reading time.
    pub fn list_items(
        &self,
        store: &Store,
        filter: &ReadingListFilter,
    ) -> Result<Vec<ReadingListEntry>, LibraryError> {
        let records = store.list_reading_items()?;
        let norm_tag = filter
            .tag
            .as_deref()
            .map(|t| t.trim().trim_start_matches('#').to_ascii_lowercase())
            .filter(|t| !t.is_empty());

        Ok(records
            .iter()
            .filter(|r| filter.status.is_none_or(|st| r.status == st))
            .filter(|r| {
                norm_tag
                    .as_deref()
                    .is_none_or(|tag| r.tags.iter().any(|t| t.eq_ignore_ascii_case(tag)))
            })
            .map(|r| ReadingListEntry::from_record(&self.dir, r))
            .collect())
    }

    /// Look up a single active Reading List item by ULID.
    pub fn get_item(
        &self,
        store: &Store,
        id: Ulid,
    ) -> Result<Option<ReadingListEntry>, LibraryError> {
        Ok(store
            .list_reading_items()?
            .into_iter()
            .find(|r| r.id == id)
            .map(|r| ReadingListEntry::from_record(&self.dir, &r)))
    }

    /// Read and parse the underlying plain-text `.md` file + YAML frontmatter from disk.
    pub fn read_document(&self, store: &Store, id: Ulid) -> Result<ReadingDocument, LibraryError> {
        let entry = self
            .get_item(store, id)?
            .ok_or(LibraryError::ReadingItemNotFound { id })?;
        let safe_path = self.resolve_safe_path(&entry.file_name)?;
        let raw_markdown = fs::read_to_string(&safe_path).map_err(|source| LibraryError::Io {
            path: safe_path.clone(),
            source,
        })?;
        let (frontmatter, body_markdown) = parse_reading_markdown(&raw_markdown, &safe_path)?;
        Ok(ReadingDocument {
            entry,
            frontmatter,
            body_markdown,
            raw_markdown,
        })
    }

    /// Update the status (`Unread`, `Reading`, `Archived`) of a Reading List item in SQLite
    /// while keeping its `reading_fts` full-text index intact.
    pub fn set_status(
        &self,
        store: &mut Store,
        id: Ulid,
        status: ReadingStatus,
        now_wall_ms: u64,
    ) -> Result<ReadingListEntry, LibraryError> {
        let mut rec = store
            .list_reading_items()?
            .into_iter()
            .find(|r| r.id == id)
            .ok_or(LibraryError::ReadingItemNotFound { id })?;

        let body = self.read_body_for_fts(&rec.file_path);
        rec.status = status;
        rec.hlc_ts = store.next_hlc(now_wall_ms);
        store.upsert_reading_item(&rec, &body)?;
        Ok(ReadingListEntry::from_record(&self.dir, &rec))
    }

    /// Mark an item as currently `Reading`.
    pub fn mark_reading(
        &self,
        store: &mut Store,
        id: Ulid,
        now_wall_ms: u64,
    ) -> Result<ReadingListEntry, LibraryError> {
        self.set_status(store, id, ReadingStatus::Reading, now_wall_ms)
    }

    /// Mark an item as `Archived` (read & filed, still searchable in FTS5).
    pub fn mark_archived(
        &self,
        store: &mut Store,
        id: Ulid,
        now_wall_ms: u64,
    ) -> Result<ReadingListEntry, LibraryError> {
        self.set_status(store, id, ReadingStatus::Archived, now_wall_ms)
    }

    /// Mark an item back to `Unread`.
    pub fn mark_unread(
        &self,
        store: &mut Store,
        id: Ulid,
        now_wall_ms: u64,
    ) -> Result<ReadingListEntry, LibraryError> {
        self.set_status(store, id, ReadingStatus::Unread, now_wall_ms)
    }

    /// Record reading scroll progress (`0.0..=100.0`) strictly in SQLite without
    /// rewriting the `.md` file on disk (`docs/reader.md` §5).
    ///
    /// Automatically transitions `Unread` -> `Reading` once scrolled past 10%.
    pub fn update_scroll_progress(
        &self,
        store: &mut Store,
        id: Ulid,
        scroll_pct: f32,
        now_wall_ms: u64,
    ) -> Result<ReadingListEntry, LibraryError> {
        let mut rec = store
            .list_reading_items()?
            .into_iter()
            .find(|r| r.id == id)
            .ok_or(LibraryError::ReadingItemNotFound { id })?;

        let clamped = scroll_pct.clamp(0.0, 100.0);
        let body = self.read_body_for_fts(&rec.file_path);
        rec.scroll_pct = clamped;
        if rec.status == ReadingStatus::Unread && clamped >= 10.0 {
            rec.status = ReadingStatus::Reading;
        }
        rec.hlc_ts = store.next_hlc(now_wall_ms);
        store.upsert_reading_item(&rec, &body)?;
        Ok(ReadingListEntry::from_record(&self.dir, &rec))
    }

    /// Full-text search across the Reading List via `omasium-store`'s `reading_fts` (BM25).
    pub fn search(
        &self,
        store: &Store,
        query: &str,
        limit: usize,
    ) -> Result<Vec<ReadingSearchHit>, LibraryError> {
        let trimmed = query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let hits = store.search_reading_list(trimmed, limit)?;
        let by_id: BTreeMap<Ulid, ReadingItemRecord> = store
            .list_reading_items()?
            .into_iter()
            .map(|r| (r.id, r))
            .collect();

        let mut out = Vec::with_capacity(hits.len());
        for hit in hits {
            if let Some(rec) = by_id.get(&hit.id) {
                out.push(ReadingSearchHit {
                    entry: ReadingListEntry::from_record(&self.dir, rec),
                    rank: hit.rank,
                });
            }
        }
        Ok(out)
    }

    /// Delete BOTH the `.md` file on disk AND its index + FTS5 row in `omasium-store`
    /// (soft-deleting with an HLC tombstone for multi-device sync).
    pub fn delete_item(
        &self,
        store: &mut Store,
        id: Ulid,
        now_wall_ms: u64,
    ) -> Result<bool, LibraryError> {
        let existing = store.list_reading_items()?.into_iter().find(|r| r.id == id);
        let Some(rec) = existing else {
            return Ok(false);
        };

        let safe_path = self.resolve_safe_path(&rec.file_path)?;
        if safe_path.exists() {
            fs::remove_file(&safe_path).map_err(|source| LibraryError::Io {
                path: safe_path,
                source,
            })?;
        }
        let deleted = store.soft_delete_reading_item(id, now_wall_ms)?;
        Ok(deleted)
    }

    /// Reconcile `reading_list.dir` on disk with `omasium-store` (`reading_list` + `reading_fts`),
    /// re-indexing externally edited `.md` files and soft-deleting rows whose files were removed.
    pub fn reindex_from_disk(
        &mut self,
        store: &mut Store,
        now_wall_ms: u64,
    ) -> Result<ReindexReport, LibraryError> {
        let mut report = ReindexReport::default();
        let existing_rows = store.list_reading_items()?;
        let mut by_file: BTreeMap<String, ReadingItemRecord> = existing_rows
            .into_iter()
            .map(|r| (r.file_path.clone(), r))
            .collect();

        let mut seen_files = BTreeSet::new();

        if self.dir.exists() {
            let entries = fs::read_dir(&self.dir).map_err(|source| LibraryError::Io {
                path: self.dir.clone(),
                source,
            })?;

            let mut files = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|source| LibraryError::Io {
                    path: self.dir.clone(),
                    source,
                })?;
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if name.starts_with('.') || !name.ends_with(".md") {
                    continue;
                }
                files.push((name.to_owned(), path));
            }
            files.sort_by(|a, b| a.0.cmp(&b.0));

            for (file_name, path) in files {
                seen_files.insert(file_name.clone());
                let raw = fs::read_to_string(&path).map_err(|source| LibraryError::Io {
                    path: path.clone(),
                    source,
                })?;
                let content_sha256 = sha256_hex(raw.as_bytes());

                if let Some(prev) = by_file.get(&file_name)
                    && prev.content_sha256 == content_sha256
                {
                    report.indexed_files += 1;
                    continue;
                }

                let Ok((fm, body)) = parse_reading_markdown(&raw, &path) else {
                    continue;
                };

                let parsed_id = fm
                    .id
                    .strip_prefix("rl_")
                    .unwrap_or(&fm.id)
                    .parse::<Ulid>()
                    .ok();

                let existing_prev = by_file.remove(&file_name);
                let id = existing_prev
                    .as_ref()
                    .map(|p| p.id)
                    .or(parsed_id)
                    .unwrap_or_else(|| self.ulids.generate(now_wall_ms));
                let status = existing_prev
                    .as_ref()
                    .map(|p| p.status)
                    .unwrap_or(fm.status);
                let scroll_pct = existing_prev.as_ref().map(|p| p.scroll_pct).unwrap_or(0.0);
                let saved_at_ms = existing_prev
                    .as_ref()
                    .map(|p| p.saved_at_ms)
                    .unwrap_or_else(|| i64::try_from(now_wall_ms).unwrap_or(0));

                let word_count = if fm.words > 0 {
                    fm.words
                } else {
                    u32::try_from(body.split_whitespace().count()).unwrap_or(u32::MAX)
                };
                let hlc_ts = store.next_hlc(now_wall_ms);
                let rec = ReadingItemRecord {
                    id,
                    url: fm.url,
                    canonical_url: fm.canonical_url,
                    title: fm.title,
                    site: fm.site,
                    author: fm.author,
                    file_path: file_name,
                    content_sha256,
                    status,
                    scroll_pct,
                    word_count,
                    tags: fm.tags,
                    saved_at_ms,
                    hlc_ts,
                    deleted_at: None,
                };
                store.upsert_reading_item(&rec, &body)?;
                report.indexed_files += 1;
                report.updated_files += 1;
            }
        }

        for (file_name, rec) in by_file {
            if !seen_files.contains(&file_name) {
                store.soft_delete_reading_item(rec.id, now_wall_ms)?;
                report.removed_missing_files += 1;
            }
        }

        Ok(report)
    }

    fn read_body_for_fts(&self, file_name: &str) -> String {
        let Ok(path) = self.resolve_safe_path(file_name) else {
            return String::new();
        };
        let Ok(raw) = fs::read_to_string(&path) else {
            return String::new();
        };
        parse_reading_markdown(&raw, &path)
            .map(|(_, body)| body)
            .unwrap_or(raw)
    }

    fn resolve_safe_path(&self, file_name: &str) -> Result<PathBuf, LibraryError> {
        if file_name.is_empty()
            || file_name.contains('/')
            || file_name.contains('\\')
            || file_name.contains("..")
            || file_name.starts_with('.')
        {
            return Err(LibraryError::PathEscape {
                path: self.dir.join(file_name),
            });
        }
        let path = self.dir.join(file_name);
        if path.parent() != Some(self.dir.as_path()) {
            return Err(LibraryError::PathEscape { path });
        }
        Ok(path)
    }

    fn allocate_unique_filename(
        &self,
        store: &Store,
        date_str: &str,
        title: &str,
        site: &str,
    ) -> Result<String, LibraryError> {
        let mut slug = slugify(title, 64);
        if slug.is_empty() {
            slug = slugify(site, 48);
        }
        if slug.is_empty() {
            slug = "article".to_owned();
        }

        let base_rendered = self
            .config
            .filename
            .replace("{date}", date_str)
            .replace("{slug}", &slug);
        let stem = base_rendered
            .strip_suffix(".md")
            .unwrap_or(&base_rendered)
            .to_owned();

        let existing_in_store: BTreeSet<String> = store
            .list_reading_items()?
            .into_iter()
            .map(|r| r.file_path)
            .collect();

        let first = format!("{stem}.md");
        if !existing_in_store.contains(&first) && !self.dir.join(&first).exists() {
            return Ok(first);
        }

        for suffix in 2u32..10_000 {
            let candidate = format!("{stem}-{suffix}.md");
            if !existing_in_store.contains(&candidate) && !self.dir.join(&candidate).exists() {
                return Ok(candidate);
            }
        }

        Err(LibraryError::InvalidFilenameTemplate {
            template: self.config.filename.clone(),
            reason: "exhausted unique filename collision suffixes".to_owned(),
        })
    }
}

fn validate_filename_template(template: &str) -> Result<(), LibraryError> {
    let trimmed = template.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || !trimmed.ends_with(".md")
    {
        return Err(LibraryError::InvalidFilenameTemplate {
            template: template.to_owned(),
            reason: "template must end with `.md` and contain no path separators".to_owned(),
        });
    }
    Ok(())
}

/// Serialize [`ReadingFrontmatter`] into canonical YAML frontmatter (`--- ... ---`).
#[must_use]
pub fn serialize_frontmatter(fm: &ReadingFrontmatter) -> String {
    let mut out = String::with_capacity(512);
    out.push_str("---\n");
    out.push_str("id: ");
    out.push_str(&fm.id);
    out.push('\n');
    out.push_str("title: ");
    out.push_str(&yaml_quote(&fm.title));
    out.push('\n');
    out.push_str("url: ");
    out.push_str(&yaml_quote(&fm.url));
    out.push('\n');
    out.push_str("canonical_url: ");
    out.push_str(&yaml_quote(&fm.canonical_url));
    out.push('\n');
    out.push_str("site: ");
    out.push_str(&yaml_quote(&fm.site));
    out.push('\n');
    if let Some(author) = &fm.author {
        out.push_str("author: ");
        out.push_str(&yaml_quote(author));
        out.push('\n');
    }
    if let Some(published) = &fm.published {
        out.push_str("published: ");
        out.push_str(&yaml_quote(published));
        out.push('\n');
    }
    out.push_str("saved_at: ");
    out.push_str(&yaml_quote(&fm.saved_at));
    out.push('\n');
    out.push_str("status: ");
    out.push_str(fm.status.as_str());
    out.push('\n');
    out.push_str(&format!("reading_minutes: {}\n", fm.reading_minutes));
    out.push_str(&format!("words: {}\n", fm.words));
    out.push_str("extraction: ");
    out.push_str(&yaml_quote(&fm.extraction));
    out.push('\n');
    out.push_str("assets: ");
    out.push_str(assets_mode_str(fm.assets));
    out.push('\n');
    out.push_str("tags: [");
    for (i, tag) in fm.tags.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        if tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            out.push_str(tag);
        } else {
            out.push_str(&yaml_quote(tag));
        }
    }
    out.push_str("]\n");
    if let Some(ws) = &fm.workspace {
        out.push_str("workspace: ");
        out.push_str(&yaml_quote(ws));
        out.push('\n');
    }
    if let Some(prof) = &fm.profile {
        out.push_str("profile: ");
        out.push_str(&yaml_quote(prof));
        out.push('\n');
    }
    out.push_str("---\n");
    out
}

/// Parse a Reading List `.md` file with YAML frontmatter into `(ReadingFrontmatter, body_markdown)`.
pub fn parse_reading_markdown(
    raw: &str,
    path: &Path,
) -> Result<(ReadingFrontmatter, String), LibraryError> {
    let trimmed_bom = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let Some(after_open) = trimmed_bom
        .strip_prefix("---\n")
        .or_else(|| trimmed_bom.strip_prefix("---\r\n"))
    else {
        return Err(LibraryError::FrontmatterParse {
            path: path.to_path_buf(),
            reason: "missing opening `---` YAML frontmatter delimiter".to_owned(),
        });
    };

    let mut fm_lines = Vec::new();
    let mut body_start_offset = None;
    let mut offset = 0usize;
    for line in after_open.split_inclusive('\n') {
        let clean = line.trim_end_matches(['\r', '\n']);
        offset += line.len();
        if clean == "---" {
            body_start_offset = Some(offset);
            break;
        }
        fm_lines.push(clean);
    }

    let Some(body_offset) = body_start_offset else {
        return Err(LibraryError::FrontmatterParse {
            path: path.to_path_buf(),
            reason: "missing closing `---` YAML frontmatter delimiter".to_owned(),
        });
    };

    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut tags: Vec<String> = Vec::new();
    let mut reading_list_tags_multiline = false;

    for line in fm_lines {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if reading_list_tags_multiline {
            if let Some(item) = t.strip_prefix("- ") {
                let unq = yaml_unquote(item.trim());
                if !unq.is_empty() {
                    tags.push(unq.to_ascii_lowercase());
                }
                continue;
            }
            reading_list_tags_multiline = false;
        }
        let Some((k, v)) = t.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        if key == "tags" {
            if val.is_empty() {
                reading_list_tags_multiline = true;
            } else {
                tags = parse_yaml_inline_list(val);
            }
        } else {
            fields.insert(key, yaml_unquote(val));
        }
    }

    let id = fields.remove("id").unwrap_or_default();
    let title = fields.remove("title").unwrap_or_default();
    let url = fields.remove("url").unwrap_or_default();
    let canonical_url = fields
        .remove("canonical_url")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| url.clone());
    let site = fields
        .remove("site")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| extract_host(&canonical_url));
    let author = fields.remove("author").filter(|s| !s.is_empty());
    let published = fields.remove("published").filter(|s| !s.is_empty());
    let saved_at = fields.remove("saved_at").unwrap_or_default();
    let status = fields
        .remove("status")
        .and_then(|s| ReadingStatus::parse(&s))
        .unwrap_or(ReadingStatus::Unread);
    let words = fields
        .remove("words")
        .or_else(|| fields.remove("word_count"))
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let reading_minutes = fields
        .remove("reading_minutes")
        .or_else(|| fields.remove("reading_time_min"))
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or_else(|| estimate_reading_minutes(words));
    let extraction = fields
        .remove("extraction")
        .unwrap_or_else(|| "article".to_owned());
    let assets = fields
        .remove("assets")
        .and_then(|s| parse_assets_mode(&s))
        .unwrap_or(ReadingListAssetsMode::Local);
    let workspace = fields.remove("workspace").filter(|s| !s.is_empty());
    let profile = fields.remove("profile").filter(|s| !s.is_empty());

    let body = after_open[body_offset..]
        .trim_start_matches(['\r', '\n'])
        .to_owned();

    Ok((
        ReadingFrontmatter {
            id,
            title,
            url,
            canonical_url,
            site,
            author,
            published,
            saved_at,
            status,
            reading_minutes,
            words,
            extraction,
            assets,
            tags,
            workspace,
            profile,
        },
        body,
    ))
}

fn assets_mode_str(mode: ReadingListAssetsMode) -> &'static str {
    match mode {
        ReadingListAssetsMode::Local => "local",
        ReadingListAssetsMode::Remote => "remote",
        ReadingListAssetsMode::None => "none",
    }
}

fn parse_assets_mode(raw: &str) -> Option<ReadingListAssetsMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "local" => Some(ReadingListAssetsMode::Local),
        "remote" => Some(ReadingListAssetsMode::Remote),
        "none" => Some(ReadingListAssetsMode::None),
        _ => None,
    }
}

fn yaml_quote(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn yaml_unquote(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        return trimmed[1..trimmed.len() - 1].replace("''", "'");
    }
    trimmed.to_owned()
}

fn parse_yaml_inline_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for piece in inner.split(',') {
        let clean = yaml_unquote(piece).trim().to_ascii_lowercase();
        if !clean.is_empty() && seen.insert(clean.clone()) {
            out.push(clean);
        }
    }
    out
}

/// Convert Markdown image embeds `![alt](url)` to `[Image: alt]` placeholders
/// for `reading_list.assets = "none"` (`docs/reader.md` §5).
#[must_use]
pub fn strip_markdown_images_to_alt(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut rest = markdown;
    while let Some(start) = rest.find("![") {
        out.push_str(&rest[..start]);
        let after_bang = &rest[start + 2..];
        let Some(alt_end) = after_bang.find("](") else {
            out.push_str("![");
            rest = after_bang;
            continue;
        };
        let alt = &after_bang[..alt_end];
        let after_paren = &after_bang[alt_end + 2..];
        let Some(close_paren) = after_paren.find(')') else {
            out.push_str("![");
            rest = after_bang;
            continue;
        };
        let alt_trimmed = alt.trim();
        if alt_trimmed.is_empty() {
            out.push_str("[Image]");
        } else {
            out.push_str("[Image: ");
            out.push_str(alt_trimmed);
            out.push(']');
        }
        rest = &after_paren[close_paren + 1..];
    }
    out.push_str(rest);
    out
}

/// Format Unix epoch milliseconds as UTC `YYYY-MM-DD`.
#[must_use]
pub fn format_utc_date(epoch_ms: i64) -> String {
    let (year, month, day, _, _, _) = epoch_ms_to_utc_parts(epoch_ms);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Format Unix epoch milliseconds as UTC RFC-3339 `YYYY-MM-DDTHH:MM:SSZ`.
#[must_use]
pub fn format_utc_iso8601(epoch_ms: i64) -> String {
    let (year, month, day, hour, minute, second) = epoch_ms_to_utc_parts(epoch_ms);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Howard Hinnant's exact civil-from-days UTC calendar conversion (zero external deps).
fn epoch_ms_to_utc_parts(epoch_ms: i64) -> (i64, u32, u32, u32, u32, u32) {
    let total_secs = epoch_ms.div_euclid(1000);
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = u32::try_from(total_secs.rem_euclid(86_400)).unwrap_or(0);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = u64::try_from(z - era * 146_097).unwrap_or(0);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let month = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    let year = y + i64::from(month <= 2);

    (year, month, day, hour, minute, second)
}

fn atomic_write_file(dir: &Path, target: &Path, content: &str) -> Result<(), LibraryError> {
    if !dir.exists() {
        fs::create_dir_all(dir).map_err(|source| LibraryError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
    }

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_path = dir.join(format!(".omasium-reading-{pid}-{seq}.tmp"));

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(LibraryError::Io {
            path: tmp_path,
            source,
        });
    }

    if let Err(source) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(LibraryError::Io {
            path: target.to_path_buf(),
            source,
        });
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

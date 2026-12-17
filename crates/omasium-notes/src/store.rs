//! Plain UTF-8 Markdown storage for owner-only Page and Workspace notes
//! (`docs/right-panel.md` §3, `BWB-1518`, `BWB-1519`, `BWB-1521`, `BWB-1522`).

use crate::error::NotesError;
use crate::key::{NoteKey, NoteScope, canonicalize_note_url};
use crate::policy::NoteAccessContext;
use omasium_config::NotesConfig;
use omasium_core::{PinId, Ulid};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Loaded or written Markdown note document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteDocument {
    pub key: NoteKey,
    pub path: PathBuf,
    pub content: String,
    pub content_sha256: String,
    pub bytes_len: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified_ms: Option<u64>,
}

/// Parsed scope metadata recovered from a Markdown filename in `notes.dir`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NoteSummaryScope {
    Workspace { slug: String },
    Pin { pin_id: PinId },
    Page { host_hint: String, url_hash: String },
    Other,
}

impl NoteSummaryScope {
    #[must_use]
    pub const fn scope(&self) -> NoteScope {
        match self {
            Self::Workspace { .. } => NoteScope::Workspace,
            Self::Pin { .. } | Self::Page { .. } | Self::Other => NoteScope::Page,
        }
    }
}

/// Metadata summary returned by [`NotesStore::list_notes`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteSummary {
    pub file_name: String,
    pub path: PathBuf,
    pub scope: NoteSummaryScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_hint: Option<String>,
    pub content_sha256: String,
    pub bytes_len: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified_ms: Option<u64>,
}

/// Expand leading `~` or `~/` against `$HOME`.
#[must_use]
pub fn expand_notes_dir(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~"
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(trimmed)
}

/// Format a DOM/Markdown selection quote and cleaned source citation for
/// `> Add selection to note` (`docs/right-panel.md` §3).
pub fn format_selection_quote(quote: &str, source_url: &str) -> Result<String, NotesError> {
    let trimmed_quote = quote.trim();
    if trimmed_quote.is_empty() {
        return Err(NotesError::EmptySelectionQuote);
    }
    let clean_source = canonicalize_note_url(source_url)?;

    let mut out = String::new();
    for line in trimmed_quote.lines() {
        let stripped = line.trim_end();
        if stripped.is_empty() {
            out.push_str(">\n");
        } else {
            out.push_str("> ");
            out.push_str(stripped);
            out.push('\n');
        }
    }
    out.push_str(">\n> — Source: <");
    out.push_str(&clean_source);
    out.push_str(">\n");
    Ok(out)
}

/// Owner-only plain UTF-8 Markdown store rooted at `notes.dir`.
#[derive(Clone, Debug)]
pub struct NotesStore {
    dir: PathBuf,
}

impl NotesStore {
    /// Create a store rooted at `dir`.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Construct a store from `omasium-config`'s [`NotesConfig`], expanding `~/`.
    #[must_use]
    pub fn from_config(config: &NotesConfig) -> Self {
        Self::new(expand_notes_dir(&config.dir))
    }

    /// Configured root directory for plain UTF-8 `.md` notes.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Resolve the deterministic `.md` file path for `key` inside `notes.dir`.
    pub fn path_for(&self, key: &NoteKey) -> Result<PathBuf, NotesError> {
        let file_name = key.file_name();
        if file_name.contains('/') || file_name.contains('\\') || file_name.contains("..") {
            return Err(NotesError::PathEscape {
                path: self.dir.join(file_name),
            });
        }
        let path = self.dir.join(file_name);
        if path.parent() != Some(self.dir.as_path()) {
            return Err(NotesError::PathEscape { path });
        }
        Ok(path)
    }

    /// Lightweight presence check driving the subtle `•` dot on `◨` (`docs/right-panel.md`).
    ///
    /// Returns `true` iff a note file exists for `key` and contains non-whitespace Markdown.
    #[must_use]
    pub fn has_note(&self, key: &NoteKey) -> bool {
        let Ok(path) = self.path_for(key) else {
            return false;
        };
        match fs::read_to_string(&path) {
            Ok(content) => !content.trim().is_empty(),
            Err(_) => false,
        }
    }

    /// Owner-enforced version of [`Self::has_note`] for broker/CLI queries.
    pub fn has_note_authorized(
        &self,
        ctx: &NoteAccessContext,
        key: &NoteKey,
    ) -> Result<bool, NotesError> {
        ctx.ensure_read_access()?;
        Ok(self.has_note(key))
    }

    /// Read an owner-only note if it exists on disk.
    pub fn read_note(
        &self,
        ctx: &NoteAccessContext,
        key: &NoteKey,
    ) -> Result<Option<NoteDocument>, NotesError> {
        ctx.ensure_read_access()?;
        let path = self.path_for(key)?;
        if !path.exists() {
            return Ok(None);
        }
        let content = fs::read_to_string(&path).map_err(|source| NotesError::Io {
            path: path.clone(),
            source,
        })?;
        let modified_ms = file_modified_ms(&path);
        Ok(Some(build_document(
            key.clone(),
            path,
            content,
            modified_ms,
        )))
    }

    /// Atomically write or replace an owner-only Markdown note.
    ///
    /// Refuses all non-owner callers and refuses silent writes from Private
    /// windows unless `ctx.explicit_private_consent == true`.
    pub fn write_note(
        &self,
        ctx: &NoteAccessContext,
        key: &NoteKey,
        content: &str,
    ) -> Result<NoteDocument, NotesError> {
        ctx.ensure_write_access()?;
        let path = self.path_for(key)?;
        atomic_write_owner_file(&self.dir, &path, content)?;
        let modified_ms = file_modified_ms(&path);
        Ok(build_document(
            key.clone(),
            path,
            content.to_owned(),
            modified_ms,
        ))
    }

    /// Append arbitrary Markdown text to a note, creating it if needed.
    pub fn append_text(
        &self,
        ctx: &NoteAccessContext,
        key: &NoteKey,
        text: &str,
    ) -> Result<NoteDocument, NotesError> {
        ctx.ensure_write_access()?;
        let path = self.path_for(key)?;
        let existing = if path.exists() {
            fs::read_to_string(&path).map_err(|source| NotesError::Io {
                path: path.clone(),
                source,
            })?
        } else {
            String::new()
        };

        let merged = merge_markdown_append(&existing, text);
        atomic_write_owner_file(&self.dir, &path, &merged)?;
        let modified_ms = file_modified_ms(&path);
        Ok(build_document(key.clone(), path, merged, modified_ms))
    }

    /// Format a quoted page selection + cleaned source citation and append it to
    /// the target note (`> Add selection to note`, `BWB-1519`).
    pub fn append_selection(
        &self,
        ctx: &NoteAccessContext,
        key: &NoteKey,
        quote: &str,
        source_url: &str,
    ) -> Result<NoteDocument, NotesError> {
        ctx.ensure_write_access()?;
        let formatted = format_selection_quote(quote, source_url)?;
        self.append_text(ctx, key, &formatted)
    }

    /// List all plain `.md` notes inside `notes.dir` in deterministic filename order.
    pub fn list_notes(&self, ctx: &NoteAccessContext) -> Result<Vec<NoteSummary>, NotesError> {
        ctx.ensure_read_access()?;
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let entries = fs::read_dir(&self.dir).map_err(|source| NotesError::Io {
            path: self.dir.clone(),
            source,
        })?;

        let mut notes = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| NotesError::Io {
                path: self.dir.clone(),
                source,
            })?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if file_name.starts_with('.') || !file_name.ends_with(".md") {
                continue;
            }
            let content = fs::read_to_string(&path).map_err(|source| NotesError::Io {
                path: path.clone(),
                source,
            })?;
            let scope = parse_summary_scope(file_name);
            let title_hint = extract_title_hint(&content);
            let content_sha256 = sha256_hex(content.as_bytes());
            let bytes_len = content.len();
            let modified_ms = file_modified_ms(&path);

            notes.push(NoteSummary {
                file_name: file_name.to_owned(),
                path,
                scope,
                title_hint,
                content_sha256,
                bytes_len,
                modified_ms,
            });
        }
        notes.sort_by(|a, b| a.file_name.cmp(&b.file_name));
        Ok(notes)
    }

    /// Delete an owner-only note file if it exists. Returns `true` if a file was removed.
    pub fn delete_note(&self, ctx: &NoteAccessContext, key: &NoteKey) -> Result<bool, NotesError> {
        ctx.ensure_write_access()?;
        let path = self.path_for(key)?;
        if !path.exists() {
            return Ok(false);
        }
        fs::remove_file(&path).map_err(|source| NotesError::Io { path, source })?;
        Ok(true)
    }
}

fn merge_markdown_append(existing: &str, addition: &str) -> String {
    let addition_trimmed = addition.trim_start_matches('\n');
    let mut out = if existing.trim().is_empty() {
        addition_trimmed.to_owned()
    } else {
        let mut buf = existing.trim_end_matches('\n').to_owned();
        buf.push_str("\n\n");
        buf.push_str(addition_trimmed);
        buf
    };
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn atomic_write_owner_file(dir: &Path, target: &Path, content: &str) -> Result<(), NotesError> {
    if !dir.exists() {
        fs::create_dir_all(dir).map_err(|source| NotesError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_path = dir.join(format!(".omasium-note-{pid}-{seq}.tmp"));

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(NotesError::Io {
            path: tmp_path,
            source,
        });
    }

    if let Err(source) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(NotesError::Io {
            path: target.to_path_buf(),
            source,
        });
    }
    Ok(())
}

fn build_document(
    key: NoteKey,
    path: PathBuf,
    content: String,
    modified_ms: Option<u64>,
) -> NoteDocument {
    let content_sha256 = sha256_hex(content.as_bytes());
    let bytes_len = content.len();
    NoteDocument {
        key,
        path,
        content,
        content_sha256,
        bytes_len,
        modified_ms,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn file_modified_ms(path: &Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let dur = modified.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(dur.as_millis()).ok()
}

fn parse_summary_scope(file_name: &str) -> NoteSummaryScope {
    let stem = file_name.strip_suffix(".md").unwrap_or(file_name);
    if let Some(slug) = stem.strip_prefix("ws-")
        && !slug.is_empty()
    {
        return NoteSummaryScope::Workspace {
            slug: slug.to_owned(),
        };
    }
    if let Some(ulid_str) = stem.strip_prefix("pin-")
        && let Ok(ulid) = Ulid::from_str(ulid_str)
    {
        return NoteSummaryScope::Pin {
            pin_id: PinId::from_ulid(ulid),
        };
    }
    if let Some(rest) = stem.strip_prefix("page-")
        && let Some((host_hint, url_hash)) = rest.rsplit_once('-')
        && url_hash.len() == 16
        && url_hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return NoteSummaryScope::Page {
            host_hint: host_hint.to_owned(),
            url_hash: url_hash.to_owned(),
        };
    }
    NoteSummaryScope::Other
}

fn extract_title_hint(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cleaned = trimmed
            .trim_start_matches('#')
            .trim_start_matches('>')
            .trim();
        if !cleaned.is_empty() {
            let truncated: String = cleaned.chars().take(120).collect();
            return Some(truncated);
        }
    }
    None
}

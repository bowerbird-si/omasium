//! Pure-Rust Saved Bookmarks, 1:1 Netscape Bookmark HTML import/export, and
//! Plain-Text local Reading List (`.md` + YAML frontmatter + SQLite FTS5) for Omasium
//! (`BWB-1523`, `BWB-1524`, `BWB-1525`, `docs/organization.md`, `docs/reader.md`).

pub mod bookmarks;
pub mod error;
pub mod migration;
pub mod netscape;
pub mod reading_list;
pub mod url;

pub use bookmarks::{
    AddBookmarkInput, BookmarkFilter, BookmarkLibrary, BookmarkSearchHit, BookmarkToggleOutcome,
    NetscapeImportOutcome, SavedBookmark, decode_path_tags, encode_path_tags,
};
pub use error::LibraryError;
pub use netscape::{
    NetscapeExportOptions, NetscapeFolder, NetscapeLink, NetscapeNode, NetscapeParseOptions,
    ParsedNetscapeBookmarks, SkippedBookmark, collect_pinned_folders_from_state,
    decode_html_entities, escape_html_attr, escape_html_text, export_netscape_html,
    parse_netscape_html, render_netscape_document,
};
pub use reading_list::{
    ReadingDocument, ReadingFrontmatter, ReadingListEntry, ReadingListFilter, ReadingListManager,
    ReadingSearchHit, ReindexReport, SaveReadingRequest, format_utc_date, format_utc_iso8601,
    parse_reading_markdown, serialize_frontmatter, strip_markdown_images_to_alt,
};
pub use url::{
    canonicalize_url, clean_url, estimate_reading_minutes, expand_tilde, extract_host,
    normalize_path_segment, normalize_path_tag, normalize_path_tag_str, slugify,
};

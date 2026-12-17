//! Owner-only Markdown notes storage and policy (`docs/right-panel.md` §3,
//! `BWB-1518`, `BWB-1519`, `BWB-1521`, `BWB-1522`).
//!
//! - Stores plain UTF-8 `.md` files in configurable `notes.dir`.
//! - Keys `Page` notes deterministically by cleaned canonical URL (stripping
//!   tracking parameters and SPA fragments) or by persistent [`omasium_core::PinId`].
//! - Keys `Workspace` scratchpads by slug (`ws-<slug>.md`).
//! - Enforces strict owner-only access (rejecting external clients, tab loans,
//!   and `OrganizeGrant` callers) and refuses silent disk writes from Private
//!   windows without explicit confirmation.

pub mod error;
pub mod key;
pub mod policy;
pub mod store;

pub use error::NotesError;
pub use key::{NoteKey, NoteScope, canonicalize_note_url, slugify_workspace};
pub use policy::{NoteAccessContext, require_explicit_private_consent, require_owner_only};
pub use store::{
    NoteDocument, NoteSummary, NoteSummaryScope, NotesStore, expand_notes_dir,
    format_selection_quote,
};

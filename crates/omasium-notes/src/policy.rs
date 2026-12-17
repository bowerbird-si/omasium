//! Strict owner-only access policy and Private-window write consent guard
//! (`docs/right-panel.md` §3, `BWB-1522`).

use crate::error::NotesError;
use omasium_broker::CallerIdentity;

/// Enforce that only a paired human `Owner` may read, write, append, list, or
/// delete notes.
///
/// External clients (`ExternalClient`), tab loans (`Loan`), and workspace
/// organization grants (`OrganizeGrant`) are unconditionally rejected.
pub fn require_owner_only(caller: &CallerIdentity) -> Result<(), NotesError> {
    match caller {
        CallerIdentity::Owner { .. } => Ok(()),
        other => Err(NotesError::OwnerOnlyDenied {
            caller_kind: other.summary().kind,
        }),
    }
}

/// Refuse any silent disk write originating from a Private window unless the
/// human owner has explicitly confirmed persisting the note to disk.
pub fn require_explicit_private_consent(
    is_private: bool,
    explicit_private_consent: bool,
) -> Result<(), NotesError> {
    if is_private && !explicit_private_consent {
        return Err(NotesError::PrivateWriteRequiresConsent);
    }
    Ok(())
}

/// Verified execution context passed into every [`crate::NotesStore`] operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteAccessContext {
    pub caller: CallerIdentity,
    /// `true` when the note operation targets or originates from a Private window.
    pub is_private: bool,
    /// Must be explicitly `true` (after an in-chrome prompt or explicit CLI flag)
    /// to write to disk when `is_private == true`.
    pub explicit_private_consent: bool,
}

impl NoteAccessContext {
    /// Construct a non-private local human owner context (UI or paired owner CLI).
    #[must_use]
    pub fn local_owner() -> Self {
        Self {
            caller: CallerIdentity::Owner {
                pairing_id: "local-owner".to_owned(),
                label: "human-owner".to_owned(),
            },
            is_private: false,
            explicit_private_consent: false,
        }
    }

    /// Construct a local human owner context originating from a Private window.
    #[must_use]
    pub fn local_owner_private(explicit_private_consent: bool) -> Self {
        Self {
            caller: CallerIdentity::Owner {
                pairing_id: "local-owner".to_owned(),
                label: "human-owner".to_owned(),
            },
            is_private: true,
            explicit_private_consent,
        }
    }

    /// Construct an access context for an authenticated broker [`CallerIdentity`].
    #[must_use]
    pub fn for_caller(
        caller: CallerIdentity,
        is_private: bool,
        explicit_private_consent: bool,
    ) -> Self {
        Self {
            caller,
            is_private,
            explicit_private_consent,
        }
    }

    /// Verify caller authority for read-only note access (`read_note`, `list_notes`, `has_note`).
    pub fn ensure_read_access(&self) -> Result<(), NotesError> {
        require_owner_only(&self.caller)
    }

    /// Verify caller authority AND Private-window consent before mutating disk.
    pub fn ensure_write_access(&self) -> Result<(), NotesError> {
        require_owner_only(&self.caller)?;
        require_explicit_private_consent(self.is_private, self.explicit_private_consent)
    }
}

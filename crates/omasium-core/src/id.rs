//! Stable ULID-backed entity identifiers strictly separate from visible rail
//! positions or list indices.

pub use omasium_engine::{ProfileId, Ulid, UlidError, UlidGenerator};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

macro_rules! define_ulid_id {
    ($(#[$meta:meta])* $name:ident, $prefix:literal) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(Ulid);

        impl $name {
            #[must_use]
            pub const fn from_ulid(ulid: Ulid) -> Self {
                Self(ulid)
            }

            #[must_use]
            pub const fn as_ulid(self) -> Ulid {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!($prefix, "_{}"), self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self.0)
            }
        }

        impl FromStr for $name {
            type Err = UlidError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                let raw = s.strip_prefix(concat!($prefix, "_")).unwrap_or(s);
                Ulid::from_str(raw).map(Self)
            }
        }
    };
}

define_ulid_id!(
    /// Stable ULID-backed browser window identifier.
    WindowId,
    "win"
);

define_ulid_id!(
    /// Stable ULID-backed logical tab identifier (persists across hibernation,
    /// cold restore, split pairing, and cross-window detach/re-attach).
    TabId,
    "tab"
);

define_ulid_id!(
    /// Stable ULID-backed optional workspace identifier.
    WorkspaceId,
    "ws"
);

define_ulid_id!(
    /// Stable ULID-backed pin identifier (used for workspace/window pins and Global Pins).
    PinId,
    "pin"
);

define_ulid_id!(
    /// Stable ULID-backed Pinned Folder identifier.
    FolderId,
    "fld"
);

define_ulid_id!(
    /// Stable ULID-backed bounded 2-pane split pair identifier.
    SplitPairId,
    "pair"
);

define_ulid_id!(
    /// Stable ULID-backed atomic organization batch / undo transaction identifier.
    BatchId,
    "batch"
);

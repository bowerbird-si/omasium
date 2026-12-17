//! Hybrid Logical Clock ([`HlcTimestamp`] and [`HlcClock`]) for deterministic
//! conflict-free multi-device sync (`docs/sync.md` §3).
//!
//! Encoded canonically as `{wall_ms:016x}-{counter:08x}-{node_id}` so ASCII
//! lexicographical order in SQLite (`ORDER BY hlc_ts`) matches total Rust `Ord`.

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;
use thiserror::Error;

/// Errors returned when parsing an [`HlcTimestamp`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum HlcError {
    #[error("invalid HLC format '{0}': expected '<16-hex-wall>-<8-hex-counter>-<node_id>'")]
    InvalidFormat(String),
    #[error("invalid HLC wall_ms hex component: {0}")]
    InvalidWallMs(String),
    #[error("invalid HLC counter hex component: {0}")]
    InvalidCounter(String),
    #[error("HLC node_id cannot be empty")]
    EmptyNodeId,
}

/// Hybrid Logical Clock timestamp `(wall_ms, counter, node_id)`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HlcTimestamp {
    pub wall_ms: u64,
    pub counter: u32,
    pub node_id: String,
}

impl HlcTimestamp {
    /// Construct a new [`HlcTimestamp`].
    pub fn new(wall_ms: u64, counter: u32, node_id: impl Into<String>) -> Result<Self, HlcError> {
        let node_id = node_id.into();
        if node_id.trim().is_empty() {
            return Err(HlcError::EmptyNodeId);
        }
        Ok(Self {
            wall_ms,
            counter,
            node_id,
        })
    }

    /// Encode into the canonical lexicographically sortable string format.
    #[must_use]
    pub fn to_canonical_string(&self) -> String {
        format!(
            "{:016x}-{:08x}-{}",
            self.wall_ms, self.counter, self.node_id
        )
    }

    /// Parse a canonical HLC string.
    pub fn parse(s: &str) -> Result<Self, HlcError> {
        let mut parts = s.splitn(3, '-');
        let wall_str = parts
            .next()
            .ok_or_else(|| HlcError::InvalidFormat(s.to_owned()))?;
        let counter_str = parts
            .next()
            .ok_or_else(|| HlcError::InvalidFormat(s.to_owned()))?;
        let node_str = parts
            .next()
            .ok_or_else(|| HlcError::InvalidFormat(s.to_owned()))?;
        if wall_str.len() != 16 || counter_str.len() != 8 {
            return Err(HlcError::InvalidFormat(s.to_owned()));
        }
        let wall_ms = u64::from_str_radix(wall_str, 16)
            .map_err(|_| HlcError::InvalidWallMs(wall_str.to_owned()))?;
        let counter = u32::from_str_radix(counter_str, 16)
            .map_err(|_| HlcError::InvalidCounter(counter_str.to_owned()))?;
        Self::new(wall_ms, counter, node_str)
    }
}

impl Ord for HlcTimestamp {
    fn cmp(&self, other: &Self) -> Ordering {
        self.wall_ms
            .cmp(&other.wall_ms)
            .then_with(|| self.counter.cmp(&other.counter))
            .then_with(|| self.node_id.cmp(&other.node_id))
    }
}

impl PartialOrd for HlcTimestamp {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for HlcTimestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_canonical_string())
    }
}

impl FromStr for HlcTimestamp {
    type Err = HlcError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for HlcTimestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_canonical_string())
    }
}

impl<'de> Deserialize<'de> for HlcTimestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(de::Error::custom)
    }
}

/// Strictly monotonic local Hybrid Logical Clock generator for a single device node.
#[derive(Clone, Debug)]
pub struct HlcClock {
    node_id: String,
    last_wall_ms: u64,
    last_counter: u32,
}

impl HlcClock {
    /// Construct a new [`HlcClock`] bound to `node_id` (e.g. device ULID or hostname).
    pub fn new(node_id: impl Into<String>) -> Result<Self, HlcError> {
        let node_id = node_id.into();
        if node_id.trim().is_empty() {
            return Err(HlcError::EmptyNodeId);
        }
        Ok(Self {
            node_id,
            last_wall_ms: 0,
            last_counter: 0,
        })
    }

    #[must_use]
    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// Advance the clock for a local event at physical time `now_wall_ms`.
    ///
    /// Guarantees strict monotonicity even when `now_wall_ms` stays constant
    /// or steps backward due to NTP/clock skew.
    pub fn tick(&mut self, now_wall_ms: u64) -> HlcTimestamp {
        if now_wall_ms > self.last_wall_ms {
            self.last_wall_ms = now_wall_ms;
            self.last_counter = 0;
        } else if let Some(next_counter) = self.last_counter.checked_add(1) {
            self.last_counter = next_counter;
        } else {
            self.last_wall_ms = self.last_wall_ms.saturating_add(1);
            self.last_counter = 0;
        }
        HlcTimestamp {
            wall_ms: self.last_wall_ms,
            counter: self.last_counter,
            node_id: self.node_id.clone(),
        }
    }

    /// Merge a remote [`HlcTimestamp`] observed at local physical time `now_wall_ms`,
    /// returning a new local timestamp strictly greater than both local and remote.
    pub fn receive(&mut self, remote: &HlcTimestamp, now_wall_ms: u64) -> HlcTimestamp {
        let max_wall = now_wall_ms.max(self.last_wall_ms).max(remote.wall_ms);
        if max_wall == self.last_wall_ms && max_wall == remote.wall_ms {
            let next = self.last_counter.max(remote.counter).saturating_add(1);
            self.last_counter = next;
        } else if max_wall == self.last_wall_ms {
            self.last_counter = self.last_counter.saturating_add(1);
        } else if max_wall == remote.wall_ms {
            self.last_wall_ms = remote.wall_ms;
            self.last_counter = remote.counter.saturating_add(1);
        } else {
            self.last_wall_ms = now_wall_ms;
            self.last_counter = 0;
        }
        HlcTimestamp {
            wall_ms: self.last_wall_ms,
            counter: self.last_counter,
            node_id: self.node_id.clone(),
        }
    }

    /// Return the latest issued timestamp, if any.
    #[must_use]
    pub fn last(&self) -> Option<HlcTimestamp> {
        if self.last_wall_ms == 0 && self.last_counter == 0 {
            None
        } else {
            Some(HlcTimestamp {
                wall_ms: self.last_wall_ms,
                counter: self.last_counter,
                node_id: self.node_id.clone(),
            })
        }
    }
}

//! Spec-compliant 128-bit Universally Unique Lexicographically Sortable Identifiers (ULID).
//!
//! Layout (big-endian):
//! - Top 48 bits: Unix timestamp in milliseconds.
//! - Bottom 80 bits: Monotonic / random payload.
//!
//! Encoded canonically as 26 Crockford Base32 characters so lexicographical
//! string order matches numeric and creation-time order.

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::fmt;
use std::str::FromStr;
use thiserror::Error;

/// Canonical Crockford Base32 alphabet.
const ENCODE_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Maximum 48-bit timestamp in milliseconds (`2^48 - 1`).
pub const MAX_TIMESTAMP_MS: u64 = (1u64 << 48) - 1;

/// Maximum 80-bit random payload (`2^80 - 1`).
pub const MAX_RANDOM: u128 = (1u128 << 80) - 1;

/// Errors returned when parsing a [`Ulid`] from Crockford Base32 text.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum UlidError {
    #[error("invalid ULID length: expected 26 characters, got {0}")]
    InvalidLength(usize),
    #[error("invalid Crockford Base32 character '{ch}' at byte offset {index}")]
    InvalidCharacter { index: usize, ch: char },
    #[error("ULID overflow: first character must encode a value <= 7")]
    Overflow,
}

/// 128-bit ULID (48-bit millisecond timestamp + 80-bit monotonic payload).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Ulid(u128);

impl Ulid {
    /// The nil (all-zero) ULID.
    pub const NIL: Self = Self(0);

    /// Construct a ULID from its raw 128-bit value.
    #[must_use]
    pub const fn from_u128(value: u128) -> Self {
        Self(value)
    }

    /// Construct a ULID from a 48-bit millisecond timestamp and 80-bit payload.
    ///
    /// Bits above 48 in `timestamp_ms` and above 80 in `random` are masked.
    #[must_use]
    pub const fn from_parts(timestamp_ms: u64, random: u128) -> Self {
        let ts = (timestamp_ms & MAX_TIMESTAMP_MS) as u128;
        let rand = random & MAX_RANDOM;
        Self((ts << 80) | rand)
    }

    /// Return the raw 128-bit representation.
    #[must_use]
    pub const fn as_u128(self) -> u128 {
        self.0
    }

    /// Extract the 48-bit Unix timestamp in milliseconds.
    #[must_use]
    pub const fn timestamp_ms(self) -> u64 {
        (self.0 >> 80) as u64
    }

    /// Extract the 80-bit payload.
    #[must_use]
    pub const fn random(self) -> u128 {
        self.0 & MAX_RANDOM
    }

    /// Encode this ULID into a 26-byte ASCII Crockford Base32 buffer.
    #[must_use]
    pub fn to_bytes_base32(self) -> [u8; 26] {
        let mut out = [0u8; 26];
        let mut v = self.0;
        for slot in out.iter_mut().rev() {
            *slot = ENCODE_ALPHABET[(v & 0x1F) as usize];
            v >>= 5;
        }
        out
    }

    /// Parse a 26-character Crockford Base32 string into a [`Ulid`].
    pub fn from_str_checked(input: &str) -> Result<Self, UlidError> {
        if input.len() != 26 {
            return Err(UlidError::InvalidLength(input.len()));
        }
        let bytes = input.as_bytes();
        let first = decode_crockford(bytes[0]).ok_or(UlidError::InvalidCharacter {
            index: 0,
            ch: bytes[0] as char,
        })?;
        // 26 * 5 = 130 bits, so the leading 5-bit digit can hold at most 3 bits (0..=7).
        if first > 7 {
            return Err(UlidError::Overflow);
        }
        let mut value = u128::from(first);
        for (idx, &b) in bytes.iter().enumerate().skip(1) {
            let digit = decode_crockford(b).ok_or(UlidError::InvalidCharacter {
                index: idx,
                ch: b as char,
            })?;
            value = (value << 5) | u128::from(digit);
        }
        Ok(Self(value))
    }
}

const fn decode_crockford(byte: u8) -> Option<u8> {
    match byte {
        b'0' | b'O' | b'o' => Some(0),
        b'1' | b'I' | b'i' | b'L' | b'l' => Some(1),
        b'2' => Some(2),
        b'3' => Some(3),
        b'4' => Some(4),
        b'5' => Some(5),
        b'6' => Some(6),
        b'7' => Some(7),
        b'8' => Some(8),
        b'9' => Some(9),
        b'A' | b'a' => Some(10),
        b'B' | b'b' => Some(11),
        b'C' | b'c' => Some(12),
        b'D' | b'd' => Some(13),
        b'E' | b'e' => Some(14),
        b'F' | b'f' => Some(15),
        b'G' | b'g' => Some(16),
        b'H' | b'h' => Some(17),
        b'J' | b'j' => Some(18),
        b'K' | b'k' => Some(19),
        b'M' | b'm' => Some(20),
        b'N' | b'n' => Some(21),
        b'P' | b'p' => Some(22),
        b'Q' | b'q' => Some(23),
        b'R' | b'r' => Some(24),
        b'S' | b's' => Some(25),
        b'T' | b't' => Some(26),
        b'V' | b'v' => Some(27),
        b'W' | b'w' => Some(28),
        b'X' | b'x' => Some(29),
        b'Y' | b'y' => Some(30),
        b'Z' | b'z' => Some(31),
        _ => None,
    }
}

impl fmt::Display for Ulid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes = self.to_bytes_base32();
        // SAFETY: `ENCODE_ALPHABET` contains only ASCII bytes.
        let s = std::str::from_utf8(&bytes).expect("Crockford Base32 is ASCII");
        f.write_str(s)
    }
}

impl fmt::Debug for Ulid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Ulid({self})")
    }
}

impl FromStr for Ulid {
    type Err = UlidError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_str_checked(s)
    }
}

impl Serialize for Ulid {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let bytes = self.to_bytes_base32();
        let s = std::str::from_utf8(&bytes).expect("Crockford Base32 is ASCII");
        serializer.serialize_str(s)
    }
}

impl<'de> Deserialize<'de> for Ulid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::from_str_checked(&s).map_err(de::Error::custom)
    }
}

/// Deterministic, strictly monotonic ULID generator.
///
/// Uses a SplitMix64-derived deterministic sequence seeded at construction so
/// headless tests produce repeatable ULIDs, while guaranteeing strict
/// monotonicity even when many IDs are minted within the same millisecond or
/// across slight backward wall-clock steps.
#[derive(Clone, Debug)]
pub struct UlidGenerator {
    last_timestamp_ms: u64,
    last_random: u128,
    rng_state: u64,
}

impl UlidGenerator {
    /// Each live owner needs a distinct sequence even when several windows are
    /// created at the same clock tick. Tests may supply a deterministic seed.
    #[must_use]
    pub fn independent() -> Self {
        use std::hash::BuildHasher;
        Self::with_seed(std::collections::hash_map::RandomState::new().hash_one(std::process::id()))
    }

    /// Create a generator seeded deterministically with `seed`.
    #[must_use]
    pub const fn with_seed(seed: u64) -> Self {
        Self {
            last_timestamp_ms: 0,
            last_random: 0,
            rng_state: seed ^ 0x9E37_79B9_7F4A_7C15,
        }
    }

    /// Generate the next strictly greater ULID for `timestamp_ms`.
    pub fn generate(&mut self, timestamp_ms: u64) -> Ulid {
        let ts = timestamp_ms & MAX_TIMESTAMP_MS;
        if ts > self.last_timestamp_ms {
            self.last_timestamp_ms = ts;
            self.last_random = self.next_random_80();
        } else if self.last_random < MAX_RANDOM {
            self.last_random += 1;
        } else {
            // Random component saturated in this millisecond; advance timestamp by 1 ms.
            self.last_timestamp_ms = (self.last_timestamp_ms + 1) & MAX_TIMESTAMP_MS;
            self.last_random = 0;
        }
        Ulid::from_parts(self.last_timestamp_ms, self.last_random)
    }

    fn next_u64(&mut self) -> u64 {
        self.rng_state = self.rng_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_random_80(&mut self) -> u128 {
        let hi = u128::from(self.next_u64() & 0xFFFF);
        let lo = u128::from(self.next_u64());
        ((hi << 64) | lo) & MAX_RANDOM
    }
}

impl Default for UlidGenerator {
    fn default() -> Self {
        Self::with_seed(0x0A51_0001)
    }
}

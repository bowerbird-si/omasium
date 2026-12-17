//! Layer 6: Pragmatic Anti-Fingerprinting Policy (`docs/shield.md` §2 Layer 6).
//!
//! Avoids advertising a unique browser User-Agent (`Omasium/1.0`), enforces third-party
//! cookie/storage partitioning and WebRTC local-IP leak protection, and offers optional
//! per-session subtle Canvas/Audio/WebGL farbling in `Strict` and Private sessions.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::types::{ShieldMode, normalize_host};

/// Standard Chrome Linux User-Agent matching Omasium's pinned Chromium 158 runtime.
///
/// Never advertise `"Omasium/1.0"` — doing so makes every request uniquely fingerprintable
/// and triggers browser-sniffing site breakage (`docs/shield.md` §2 Layer 6).
pub const STANDARD_CHROME_LINUX_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36";

/// Third-party cookie and storage partitioning posture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CookieStoragePolicy {
    /// Shield is `Off` on this host: no additional cookie/storage restrictions.
    Unrestricted,
    /// `Standard` mode: strict third-party cookie and storage partitioning (CHIPS/state partitioning).
    StandardPartitioned,
    /// `Strict` mode: block third-party cookies and isolate all third-party storage.
    StrictBlockThirdParty,
}

/// WebRTC local-IP leak mitigation policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebRtcIpPolicy {
    /// Shield is `Off`: default Chromium WebRTC ICE candidate behavior.
    Default,
    /// `Standard` mode: expose only the default public route interface (hide LAN mDNS/RFC1918 IPs).
    DefaultPublicInterfaceOnly,
    /// `Strict` mode: disable non-proxied UDP for WebRTC to prevent direct IP disclosure.
    DisableNonProxiedUdp,
}

/// Level of subtle Canvas/Audio/WebGL farbling applied per session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FarblingLevel {
    /// No deterministic noise injected (`Off` or ordinary `Standard` browsing).
    Off,
    /// Subtle per-session, per-eTLD+1 deterministic farbling (`Strict` or Private windows).
    SessionSubtle,
}

/// Configuration for optional Canvas/Audio/WebGL session farbling.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FarblingConfig {
    pub level: FarblingLevel,
    /// Optional 32-byte per-session entropy seed used to derive per-domain noise tokens.
    pub session_seed: Option<[u8; 32]>,
    pub canvas: bool,
    pub audio: bool,
    pub webgl: bool,
}

impl FarblingConfig {
    pub const fn off() -> Self {
        Self {
            level: FarblingLevel::Off,
            session_seed: None,
            canvas: false,
            audio: false,
            webgl: false,
        }
    }

    pub const fn session_subtle(session_seed: Option<[u8; 32]>) -> Self {
        Self {
            level: FarblingLevel::SessionSubtle,
            session_seed,
            canvas: true,
            audio: true,
            webgl: true,
        }
    }
}

/// Effective Layer 6 anti-fingerprinting descriptor for a navigation / browser context.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntiFingerprintPolicy {
    pub mode: ShieldMode,
    pub is_private: bool,
    /// Standard Chrome Linux User-Agent (never contains `"Omasium"`).
    pub user_agent: String,
    pub cookie_storage: CookieStoragePolicy,
    pub webrtc_ip_policy: WebRtcIpPolicy,
    /// Emit Global Privacy Control (`Sec-GPC: 1`) header when Shield is active.
    pub send_gpc: bool,
    pub farbling: FarblingConfig,
}

impl AntiFingerprintPolicy {
    /// Compute the effective Layer 6 policy for a given [`ShieldMode`], privacy flag, and
    /// optional per-session farbling seed.
    pub fn for_mode(mode: ShieldMode, is_private: bool, session_seed: Option<[u8; 32]>) -> Self {
        match mode {
            ShieldMode::Off => Self {
                mode,
                is_private,
                user_agent: STANDARD_CHROME_LINUX_UA.to_owned(),
                cookie_storage: CookieStoragePolicy::Unrestricted,
                webrtc_ip_policy: WebRtcIpPolicy::Default,
                send_gpc: false,
                farbling: FarblingConfig::off(),
            },
            ShieldMode::Standard => Self {
                mode,
                is_private,
                user_agent: STANDARD_CHROME_LINUX_UA.to_owned(),
                cookie_storage: CookieStoragePolicy::StandardPartitioned,
                webrtc_ip_policy: WebRtcIpPolicy::DefaultPublicInterfaceOnly,
                send_gpc: true,
                farbling: if is_private {
                    FarblingConfig::session_subtle(session_seed)
                } else {
                    FarblingConfig::off()
                },
            },
            ShieldMode::Strict => Self {
                mode,
                is_private,
                user_agent: STANDARD_CHROME_LINUX_UA.to_owned(),
                cookie_storage: CookieStoragePolicy::StrictBlockThirdParty,
                webrtc_ip_policy: WebRtcIpPolicy::DisableNonProxiedUdp,
                send_gpc: true,
                farbling: FarblingConfig::session_subtle(session_seed),
            },
        }
    }
}

/// Derive a deterministic 32-byte per-domain farbling token from a session seed.
///
/// Using `SHA-256(session_seed || 0x00 || normalized_domain)` guarantees consistent
/// canvas/audio/WebGL readouts within a single site & session (preventing interactive app
/// breakage) while unlinking fingerprints across distinct domains and fresh sessions.
pub fn derive_domain_farbling_token(session_seed: &[u8; 32], domain: &str) -> [u8; 32] {
    let normalized = normalize_host(domain);
    let mut hasher = Sha256::new();
    hasher.update(session_seed);
    hasher.update([0u8]);
    hasher.update(normalized.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Derive a deterministic subtle farbling scalar in `[-1.0, 1.0]` for a specific API surface
/// (e.g., `"canvas"`, `"audio"`, `"webgl"`).
pub fn derive_farbling_noise_unit(session_seed: &[u8; 32], domain: &str, surface: &str) -> f64 {
    let domain_token = derive_domain_farbling_token(session_seed, domain);
    let mut hasher = Sha256::new();
    hasher.update(domain_token);
    hasher.update([0xffu8]);
    hasher.update(surface.as_bytes());
    let digest = hasher.finalize();
    let raw = u64::from_le_bytes(digest[..8].try_into().unwrap_or([0; 8]));
    let unit = (raw as f64) / (u64::MAX as f64); // [0.0, 1.0]
    (unit * 2.0) - 1.0
}

/// Verify that a User-Agent string follows the standard Chrome Linux posture and does NOT
/// advertise `"Omasium"`.
pub fn is_standard_chrome_linux_ua(ua: &str) -> bool {
    let lower = ua.to_ascii_lowercase();
    !lower.contains("omasium")
        && ua.contains("X11; Linux")
        && ua.contains("Chrome/")
        && ua.contains("Safari/")
}

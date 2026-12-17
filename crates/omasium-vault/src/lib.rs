//! Optional zero-storage native password-manager bridge (`omasium-vault`) and
//! Linux vault/passkey setup diagnostics (`BWB-1676`, `docs/auth-extensions.md`).
//!
//! - Zero built-in password database: delegates exclusively to local CLI/socket
//!   vault managers (`1password`/`op`, `bitwarden`/`rbw`, `keepassxc`, `pass`/`gopass`).
//! - Strict committed-origin and exact eTLD+1 matching with unconditional refusal
//!   of silent autofill into mismatched cross-origin `<iframe>`s.
//! - Read-only Linux host diagnostics powering `omasium setup vault` and
//!   `omasium auth passkey-check` (including static `"world": "MAIN"` dual-passkey
//!   extension manifest conflict detection).

pub mod backend;
pub mod bridge;
pub mod diagnostics;
pub mod error;
pub mod origin;

pub use backend::{
    BackendAvailability, BackendStatus, BitwardenBackend, ClipboardAutoClear, CredentialSummary,
    DEFAULT_CLEAR_CLIPBOARD_SECS, KeePassXcBackend, MockVaultBackend, OnePasswordBackend,
    OpItemSummary, PassBackend, PassVariant, RbwListRow, SecretString, TotpResult, VaultBackend,
    VaultBackendKind, VaultCredential, VaultQuery, parse_keepassxc_show_output,
    parse_op_item_detail_json, parse_op_item_list_json, parse_pass_entry, parse_rbw_list_tsv,
    parse_rbw_raw_item_json,
};
pub use bridge::{
    AutofillContext, AutofillDecision, MatchedCredential, VaultBridge, require_vault_owner_access,
};
pub use diagnostics::{
    BluezReport, CliToolStatus, HidrawDeviceInfo, HidrawReport, NativeHostDirReport,
    NativeMessagingManifestInfo, OnePasswordAllowlistReport, PasskeyCheckPaths, PasskeyCheckReport,
    PasskeyConflict, PasskeyExtensionScanReport, PasskeyReadiness, ScannedExtension,
    VaultSetupPaths, VaultSetupReport, evaluate_onepassword_allowlist, inspect_extension_manifest,
    inspect_onepassword_allowlist, inspect_passkey_environment, inspect_vault_setup,
    scan_passkey_extension_conflicts,
};
pub use error::VaultError;
pub use origin::{
    CommittedOrigin, FrameOriginCheck, MatchStrength, OriginMatchPolicy, OriginMatcher,
    registrable_domain_for_host,
};

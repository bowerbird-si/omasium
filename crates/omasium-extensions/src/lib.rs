//! Pure-Rust MV3 Extension Lifecycle, CRX3 Verifier & Safe Unpacker, Profile-Scoped
//! Registry, CEF 158 Launch Policy, and Linux `NativeMessagingHosts` Projection for Omasium
//! (`BWB-1673`, `BWB-1671`, `docs/auth-extensions.md`, `docs/phase-3-auth-extensions.md`).
//!
//! # Architecture
//! - [`crx3`]: Pure-Rust CRX3 binary parser, RSA/ECDSA cryptographic signature verifier (`ring`),
//!   deterministic 32-character Chrome extension ID calculator (`a..=p`), and hardened atomic ZIP
//!   unpacker (zip-slip/traversal/symlink/zip-bomb protection, sibling staging dir + atomic swap).
//! - [`manifest`]: MV3/MV2 `manifest.json` parser, `__MSG_*__` default-locale resolution,
//!   known password-manager classification (1Password, Bitwarden, Proton Pass, KeePassXC-Browser),
//!   and deterministic dual-passkey-extension `"world": "MAIN"` conflict detection.
//! - [`registry`]: Per-profile atomic `extensions.json` catalog (`0700`/`0600`), hard max-2 top-bar
//!   pinning (`MAX_PINNED_EXTENSIONS = 2`, default 0, typed [`ExtensionsError::PinnedLimitReached`]),
//!   CEF 158 [`CefExtensionLaunchPlan`] (unconditional zero-extension isolation for Private/Incognito
//!   and agent workers), and offline Chrome Web Store / custom update XML evaluation.
//! - [`native_messaging`]: Linux `NativeMessagingHosts` discovery, binary executability validation,
//!   precedence-ordered symlink projection into `<root_cache_path>/NativeMessagingHosts/`, stale &
//!   dangling symlink cleanup, and [`NativeMessagingAudit`] diagnostics.

pub mod crx3;
pub mod error;
pub mod manifest;
pub mod native_messaging;
pub mod registry;

pub use crx3::{
    AsymmetricKeyProof, CRX3_MAGIC, CRX3_SIGNED_DATA_PREFIX, CRX3_VERSION, Crx3VerifyMode,
    CrxFileHeader, DEFAULT_MAX_FILE_COUNT, DEFAULT_MAX_HEADER_BYTES, DEFAULT_MAX_PATH_DEPTH,
    DEFAULT_MAX_UNPACKED_BYTES, ParsedCrx3, SignedData, SyntheticZipEntry, UnpackLimits,
    UnpackSummary, UnpackedCrx3, VerifiedProofSummary, build_crx3_signed_message,
    build_signed_crx3_ecdsa, build_zip_bytes, crx_id_from_public_key, crx_id_to_extension_id,
    extension_id_from_manifest_key, extension_id_from_public_key, extension_id_to_crx_id,
    is_valid_extension_id, list_zip_entries, parse_and_verify_crx3, parse_crx3_with_mode,
    unpack_crx3_bytes, unpack_crx3_file, unpack_zip_safe, validate_extension_id,
    validate_zip_entry_path,
};
pub use error::ExtensionsError;
pub use manifest::{
    ActionManifest, BackgroundManifest, CommandManifest, CommandSuggestedKey,
    ContentScriptManifest, ContentScriptWorld, ExtensionCapabilities, ExtensionManifest,
    ExternallyConnectable, IconSpec, KnownPasswordManager, PasskeyCandidate, PasskeyConflict,
    PasskeyProviderSummary, WebAccessibleResource, analyze_capabilities, detect_passkey_conflicts,
    load_locale_messages, load_manifest_from_dir, parse_locale_messages_str, parse_manifest_str,
    resolve_i18n_string, resolve_manifest_messages,
};
pub use native_messaging::{
    BrokenBinaryReason, BrokenBinaryRecord, InvalidManifestRecord, NATIVE_MESSAGING_HOSTS_SUBDIR,
    NativeHostSourceDir, NativeHostSourceTier, NativeMessagingAudit, NativeMessagingHostManifest,
    NativeMessagingSources, ProjectedHostRecord, ProjectionAction, ShadowedHostRecord,
    SourceDirAudit, is_valid_allowed_origin, is_valid_native_host_name, known_native_host_manager,
    parse_native_host_manifest_str, project_native_messaging_hosts, target_dir_for_root_cache,
    validate_host_binary,
};
pub use registry::{
    CATALOG_FILENAME, CATALOG_SCHEMA_VERSION, CHROME_WEB_STORE_UPDATE_URL, CefExtensionLaunchPlan,
    DEFAULT_CHROMIUM_PROD_VERSION, ExtensionCatalog, ExtensionVersion, InstallSource,
    InstalledExtension, LaunchProfileKind, MAX_PINNED_EXTENSIONS, ProfileExtensionRegistry,
    SiteAccessMode, UpdateAvailability, UpdateCheckRequest, UpdateManifestEntry,
    evaluate_update_entry, parse_update_manifest_xml,
};

//! Pluggable zero-storage [`VaultBackend`] trait and local CLI/socket adapters for
//! `1password` (`op`), `bitwarden` (`rbw`), `keepassxc` (`keepassxc-cli` / `keepassxc-proxy`),
//! `pass` / `gopass`, plus deterministic [`MockVaultBackend`] (`BWB-1676`, `docs/auth-extensions.md` §3).

use crate::error::VaultError;
use crate::origin::{CommittedOrigin, OriginMatchPolicy, OriginMatcher};
pub use omasium_config::VaultBackend as VaultBackendKind;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Default clipboard auto-clear interval for copied TOTP codes (`docs/auth-extensions.md` §3).
pub const DEFAULT_CLEAR_CLIPBOARD_SECS: u64 = 30;

/// Transient in-memory secret string that NEVER reveals plaintext in `Debug`
/// output and scrubs its byte buffer on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    #[must_use]
    pub fn new(secret: impl Into<String>) -> Self {
        Self(secret.into())
    }

    /// Explicitly access the inner secret solely at the trusted CEF/clipboard boundary.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        // SAFETY: We overwrite the owned Vec<u8> bytes before deallocation so
        // transient secrets do not linger in freed heap memory.
        let bytes = unsafe { self.0.as_bytes_mut() };
        for b in bytes.iter_mut() {
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

/// Configurable clipboard auto-clear metadata attached to TOTP retrievals and autofill payloads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardAutoClear {
    /// Seconds after which the copied TOTP code MUST be cleared (`0` disables).
    pub clear_after_secs: u64,
    /// Configured keyboard shortcut that summoned the GPUI Vault Picker.
    pub trigger: String,
}

impl Default for ClipboardAutoClear {
    fn default() -> Self {
        Self {
            clear_after_secs: DEFAULT_CLEAR_CLIPBOARD_SECS,
            trigger: "Ctrl+Shift+\\".to_owned(),
        }
    }
}

impl ClipboardAutoClear {
    /// Compute the wall-clock deadline (`copied_at_ms + clear_after_secs * 1000`),
    /// returning `None` if auto-clear is disabled (`clear_after_secs == 0`).
    #[must_use]
    pub const fn deadline_ms(&self, copied_at_ms: u64) -> Option<u64> {
        if self.clear_after_secs == 0 {
            None
        } else {
            Some(copied_at_ms.saturating_add(self.clear_after_secs.saturating_mul(1000)))
        }
    }
}

/// Transient credential returned by a local [`VaultBackend`] (never persisted by Omasium).
#[derive(Clone, PartialEq, Eq)]
pub struct VaultCredential {
    pub item_id: String,
    pub title: String,
    pub username: String,
    pub password: SecretString,
    /// Origin URLs or hostnames associated with this login in the user's vault.
    pub origins: Vec<String>,
    pub has_totp: bool,
    pub vault_name: Option<String>,
}

impl fmt::Debug for VaultCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultCredential")
            .field("item_id", &self.item_id)
            .field("title", &self.title)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("origins", &self.origins)
            .field("has_totp", &self.has_totp)
            .field("vault_name", &self.vault_name)
            .finish()
    }
}

/// Non-secret credential summary safe for GPUI picker rows and JSON telemetry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialSummary {
    pub item_id: String,
    pub title: String,
    pub username: String,
    pub origins: Vec<String>,
    pub has_totp: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vault_name: Option<String>,
}

impl VaultCredential {
    /// Return a secret-free summary safe for display or structured logs.
    #[must_use]
    pub fn summary(&self) -> CredentialSummary {
        CredentialSummary {
            item_id: self.item_id.clone(),
            title: self.title.clone(),
            username: self.username.clone(),
            origins: self.origins.clone(),
            has_totp: self.has_totp,
            vault_name: self.vault_name.clone(),
        }
    }
}

/// Live TOTP one-time code with configurable clipboard auto-clear metadata.
#[derive(Clone, PartialEq, Eq)]
pub struct TotpResult {
    pub item_id: String,
    pub code: SecretString,
    pub period_secs: u64,
    pub clipboard_clear: ClipboardAutoClear,
}

impl fmt::Debug for TotpResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TotpResult")
            .field("item_id", &self.item_id)
            .field("code", &"[REDACTED]")
            .field("period_secs", &self.period_secs)
            .field("clipboard_clear", &self.clipboard_clear)
            .finish()
    }
}

/// Runtime readiness of a local vault backend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BackendAvailability {
    Ready,
    Locked,
    MissingBinary,
    Disabled,
    Error { message: String },
}

/// Status snapshot reported by [`VaultBackend::status`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendStatus {
    pub kind: VaultBackendKind,
    pub name: String,
    pub availability: BackendAvailability,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Verified origin query passed from `VaultBridge` into a [`VaultBackend`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaultQuery {
    pub target_origin: CommittedOrigin,
    pub registrable_domain: String,
    pub profile_name: String,
}

impl VaultQuery {
    #[must_use]
    pub fn new(target_origin: CommittedOrigin, profile_name: impl Into<String>) -> Self {
        let registrable_domain = target_origin.registrable_domain();
        Self {
            target_origin,
            registrable_domain,
            profile_name: profile_name.into(),
        }
    }
}

/// Pluggable local password-manager bridge trait (`docs/auth-extensions.md` §3).
///
/// Omasium never ships a built-in password database: every implementation delegates
/// directly to the user's existing local vault CLI/socket (or an in-memory mock in tests).
pub trait VaultBackend: Send + Sync {
    /// Configured backend kind (`1password`, `bitwarden`, `keepassxc`, `pass`, `gopass`).
    fn kind(&self) -> VaultBackendKind;

    /// Human-readable backend label.
    fn name(&self) -> &str;

    /// Non-mutating readiness probe (installed binary, socket presence, unlock status).
    fn status(&self) -> BackendStatus;

    /// Query candidate logins for `query`. Returned entries are still strictly filtered
    /// by [`OriginMatcher`] inside [`crate::VaultBridge`] before autofill.
    fn list_credentials(&self, query: &VaultQuery) -> Result<Vec<VaultCredential>, VaultError>;

    /// Retrieve a live TOTP one-time code for `item_id` if supported and configured.
    fn get_totp(&self, item_id: &str) -> Result<Option<TotpResult>, VaultError>;
}

// ---------------------------------------------------------------------------
// 1Password (`op` CLI) adapter
// ---------------------------------------------------------------------------

/// Local `op` CLI adapter (paired with 1Password Desktop biometric/Polkit unlock).
#[derive(Clone, Debug)]
pub struct OnePasswordBackend {
    binary: PathBuf,
    account: Option<String>,
    vault: Option<String>,
}

impl Default for OnePasswordBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl OnePasswordBackend {
    #[must_use]
    pub fn new() -> Self {
        Self {
            binary: PathBuf::from("op"),
            account: None,
            vault: None,
        }
    }

    #[must_use]
    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = binary.into();
        self
    }

    #[must_use]
    pub fn with_account(mut self, account: impl Into<String>) -> Self {
        self.account = Some(account.into());
        self
    }

    #[must_use]
    pub fn with_vault(mut self, vault: impl Into<String>) -> Self {
        self.vault = Some(vault.into());
        self
    }

    fn base_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(account) = &self.account {
            args.push("--account".to_owned());
            args.push(account.clone());
        }
        if let Some(vault) = &self.vault {
            args.push("--vault".to_owned());
            args.push(vault.clone());
        }
        args
    }
}

impl VaultBackend for OnePasswordBackend {
    fn kind(&self) -> VaultBackendKind {
        VaultBackendKind::OnePassword
    }

    fn name(&self) -> &str {
        "1password (op)"
    }

    fn status(&self) -> BackendStatus {
        let Some(found) = find_executable(&self.binary) else {
            return BackendStatus {
                kind: self.kind(),
                name: self.name().to_owned(),
                availability: BackendAvailability::MissingBinary,
                binary_path: None,
                socket_path: None,
                detail: Some("`op` CLI not found in PATH".to_owned()),
            };
        };
        let out = Command::new(&found).arg("--version").output();
        match out {
            Ok(o) if o.status.success() => {
                let ver = String::from_utf8_lossy(&o.stdout).trim().to_owned();
                BackendStatus {
                    kind: self.kind(),
                    name: self.name().to_owned(),
                    availability: BackendAvailability::Ready,
                    binary_path: Some(found),
                    socket_path: None,
                    detail: Some(format!("op {ver}")),
                }
            }
            Ok(o) => BackendStatus {
                kind: self.kind(),
                name: self.name().to_owned(),
                availability: BackendAvailability::Error {
                    message: String::from_utf8_lossy(&o.stderr).trim().to_owned(),
                },
                binary_path: Some(found),
                socket_path: None,
                detail: None,
            },
            Err(err) => BackendStatus {
                kind: self.kind(),
                name: self.name().to_owned(),
                availability: BackendAvailability::Error {
                    message: err.to_string(),
                },
                binary_path: Some(found),
                socket_path: None,
                detail: None,
            },
        }
    }

    fn list_credentials(&self, query: &VaultQuery) -> Result<Vec<VaultCredential>, VaultError> {
        let Some(bin) = find_executable(&self.binary) else {
            return Err(VaultError::BackendUnavailable {
                backend: self.name().to_owned(),
                detail: "`op` CLI not found in PATH".to_owned(),
            });
        };

        let mut list_args = vec![
            "item".to_owned(),
            "list".to_owned(),
            "--categories".to_owned(),
            "Login".to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
        ];
        list_args.extend(self.base_args());

        let list_stdout = run_cli_capture(&bin, &list_args, self.name())?;
        let summaries = parse_op_item_list_json(&list_stdout)?;

        let matcher = OriginMatcher::new(OriginMatchPolicy::ExactRegistrableDomain);
        let mut out = Vec::new();
        for summary in summaries {
            let matches_origin = summary.urls.iter().any(|u| {
                matcher
                    .match_candidate_url(&query.target_origin, u)
                    .is_some()
            });
            if !matches_origin {
                continue;
            }
            let mut get_args = vec![
                "item".to_owned(),
                "get".to_owned(),
                summary.id.clone(),
                "--format".to_owned(),
                "json".to_owned(),
            ];
            get_args.extend(self.base_args());
            let detail_stdout = run_cli_capture(&bin, &get_args, self.name())?;
            if let Some(cred) = parse_op_item_detail_json(&detail_stdout)? {
                out.push(cred);
            }
        }
        Ok(out)
    }

    fn get_totp(&self, item_id: &str) -> Result<Option<TotpResult>, VaultError> {
        let Some(bin) = find_executable(&self.binary) else {
            return Err(VaultError::BackendUnavailable {
                backend: self.name().to_owned(),
                detail: "`op` CLI not found in PATH".to_owned(),
            });
        };
        let mut args = vec![
            "item".to_owned(),
            "get".to_owned(),
            item_id.to_owned(),
            "--otp".to_owned(),
        ];
        args.extend(self.base_args());
        let code = run_cli_capture(&bin, &args, self.name())?;
        let trimmed = code.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        Ok(Some(TotpResult {
            item_id: item_id.to_owned(),
            code: SecretString::new(trimmed),
            period_secs: 30,
            clipboard_clear: ClipboardAutoClear::default(),
        }))
    }
}

/// Lightweight parsed summary from `op item list --format json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpItemSummary {
    pub id: String,
    pub title: String,
    pub urls: Vec<String>,
    pub vault_name: Option<String>,
}

/// Parse JSON array returned by `op item list --categories Login --format json`.
pub fn parse_op_item_list_json(raw: &str) -> Result<Vec<OpItemSummary>, VaultError> {
    let items: Vec<Value> = serde_json::from_str(raw).map_err(|err| VaultError::ParseError {
        backend: "1password (op)".to_owned(),
        detail: err.to_string(),
    })?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_owned();
        let vault_name = item
            .get("vault")
            .and_then(|v| v.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let urls = item
            .get("urls")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|u| u.get("href").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        out.push(OpItemSummary {
            id: id.to_owned(),
            title,
            urls,
            vault_name,
        });
    }
    Ok(out)
}

/// Parse JSON object returned by `op item get <id> --format json`.
pub fn parse_op_item_detail_json(raw: &str) -> Result<Option<VaultCredential>, VaultError> {
    let item: Value = serde_json::from_str(raw).map_err(|err| VaultError::ParseError {
        backend: "1password (op)".to_owned(),
        detail: err.to_string(),
    })?;
    let Some(id) = item.get("id").and_then(Value::as_str) else {
        return Ok(None);
    };
    let title = item
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(id)
        .to_owned();
    let vault_name = item
        .get("vault")
        .and_then(|v| v.get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let origins = item
        .get("urls")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|u| u.get("href").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();

    let mut username = String::new();
    let mut password = String::new();
    let mut has_totp = false;

    if let Some(fields) = item.get("fields").and_then(Value::as_array) {
        for field in fields {
            let purpose = field.get("purpose").and_then(Value::as_str).unwrap_or("");
            let field_type = field.get("type").and_then(Value::as_str).unwrap_or("");
            let value = field.get("value").and_then(Value::as_str).unwrap_or("");
            if purpose.eq_ignore_ascii_case("USERNAME") {
                username = value.to_owned();
            } else if purpose.eq_ignore_ascii_case("PASSWORD") {
                password = value.to_owned();
            } else if field_type.eq_ignore_ascii_case("OTP")
                || !field
                    .get("totp")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .is_empty()
            {
                has_totp = true;
            }
        }
    }

    Ok(Some(VaultCredential {
        item_id: id.to_owned(),
        title,
        username,
        password: SecretString::new(password),
        origins,
        has_totp,
        vault_name,
    }))
}

// ---------------------------------------------------------------------------
// Bitwarden (`rbw`) adapter
// ---------------------------------------------------------------------------

/// Local `rbw` (Rust Bitwarden daemon) adapter.
#[derive(Clone, Debug)]
pub struct BitwardenBackend {
    binary: PathBuf,
}

impl Default for BitwardenBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl BitwardenBackend {
    #[must_use]
    pub fn new() -> Self {
        Self {
            binary: PathBuf::from("rbw"),
        }
    }

    #[must_use]
    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = binary.into();
        self
    }
}

impl VaultBackend for BitwardenBackend {
    fn kind(&self) -> VaultBackendKind {
        VaultBackendKind::Bitwarden
    }

    fn name(&self) -> &str {
        "bitwarden (rbw)"
    }

    fn status(&self) -> BackendStatus {
        let Some(found) = find_executable(&self.binary) else {
            return BackendStatus {
                kind: self.kind(),
                name: self.name().to_owned(),
                availability: BackendAvailability::MissingBinary,
                binary_path: None,
                socket_path: None,
                detail: Some("`rbw` binary not found in PATH".to_owned()),
            };
        };
        match Command::new(&found).arg("unlocked").output() {
            Ok(o) if o.status.success() => BackendStatus {
                kind: self.kind(),
                name: self.name().to_owned(),
                availability: BackendAvailability::Ready,
                binary_path: Some(found),
                socket_path: None,
                detail: Some("rbw agent unlocked".to_owned()),
            },
            Ok(_) => BackendStatus {
                kind: self.kind(),
                name: self.name().to_owned(),
                availability: BackendAvailability::Locked,
                binary_path: Some(found),
                socket_path: None,
                detail: Some("run `rbw unlock` to unlock Bitwarden vault".to_owned()),
            },
            Err(err) => BackendStatus {
                kind: self.kind(),
                name: self.name().to_owned(),
                availability: BackendAvailability::Error {
                    message: err.to_string(),
                },
                binary_path: Some(found),
                socket_path: None,
                detail: None,
            },
        }
    }

    fn list_credentials(&self, query: &VaultQuery) -> Result<Vec<VaultCredential>, VaultError> {
        let Some(bin) = find_executable(&self.binary) else {
            return Err(VaultError::BackendUnavailable {
                backend: self.name().to_owned(),
                detail: "`rbw` binary not found in PATH".to_owned(),
            });
        };

        let unlocked = Command::new(&bin).arg("unlocked").status().map_err(|err| {
            VaultError::CommandFailed {
                program: bin.display().to_string(),
                detail: err.to_string(),
            }
        })?;
        if !unlocked.success() {
            return Err(VaultError::BackendLocked {
                backend: self.name().to_owned(),
            });
        }

        let list_out = run_cli_capture(
            &bin,
            &[
                "list".to_owned(),
                "--fields".to_owned(),
                "id,name,user,folder".to_owned(),
            ],
            self.name(),
        )?;
        let entries = parse_rbw_list_tsv(&list_out);

        let domain_lower = query.registrable_domain.to_ascii_lowercase();
        let mut results = Vec::new();
        for entry in entries {
            let name_matches = entry.name.to_ascii_lowercase().contains(&domain_lower)
                || entry
                    .name
                    .to_ascii_lowercase()
                    .contains(&query.target_origin.host);
            if !name_matches {
                continue;
            }
            let raw = run_cli_capture(
                &bin,
                &["get".to_owned(), "--raw".to_owned(), entry.id.clone()],
                self.name(),
            )?;
            if let Some(cred) = parse_rbw_raw_item_json(&raw)? {
                results.push(cred);
            }
        }
        Ok(results)
    }

    fn get_totp(&self, item_id: &str) -> Result<Option<TotpResult>, VaultError> {
        let Some(bin) = find_executable(&self.binary) else {
            return Err(VaultError::BackendUnavailable {
                backend: self.name().to_owned(),
                detail: "`rbw` binary not found in PATH".to_owned(),
            });
        };
        let out = run_cli_capture(&bin, &["code".to_owned(), item_id.to_owned()], self.name())?;
        let trimmed = out.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        Ok(Some(TotpResult {
            item_id: item_id.to_owned(),
            code: SecretString::new(trimmed),
            period_secs: 30,
            clipboard_clear: ClipboardAutoClear::default(),
        }))
    }
}

/// Row parsed from `rbw list --fields id,name,user,folder`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RbwListRow {
    pub id: String,
    pub name: String,
    pub user: String,
    pub folder: Option<String>,
}

/// Parse tab-separated output of `rbw list --fields id,name,user,folder`.
#[must_use]
pub fn parse_rbw_list_tsv(raw: &str) -> Vec<RbwListRow> {
    raw.lines()
        .filter_map(|line| {
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                return None;
            }
            let mut cols = trimmed.split('\t');
            let id = cols.next()?.trim().to_owned();
            let name = cols.next().unwrap_or("").trim().to_owned();
            let user = cols.next().unwrap_or("").trim().to_owned();
            let folder = cols
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if id.is_empty() {
                return None;
            }
            Some(RbwListRow {
                id,
                name,
                user,
                folder,
            })
        })
        .collect()
}

/// Parse JSON output of `rbw get --raw <id>`.
pub fn parse_rbw_raw_item_json(raw: &str) -> Result<Option<VaultCredential>, VaultError> {
    let val: Value = serde_json::from_str(raw).map_err(|err| VaultError::ParseError {
        backend: "bitwarden (rbw)".to_owned(),
        detail: err.to_string(),
    })?;
    let Some(id) = val.get("id").and_then(Value::as_str) else {
        return Ok(None);
    };
    let title = val
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(id)
        .to_owned();
    let vault_name = val.get("folder").and_then(Value::as_str).map(str::to_owned);
    let data = val.get("data").unwrap_or(&val);
    let username = data
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let password = data
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let has_totp = data
        .get("totp")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let origins = data
        .get("uris")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|u| {
                    u.get("uri")
                        .and_then(Value::as_str)
                        .or_else(|| u.as_str())
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(Some(VaultCredential {
        item_id: id.to_owned(),
        title,
        username,
        password: SecretString::new(password),
        origins,
        has_totp,
        vault_name,
    }))
}

// ---------------------------------------------------------------------------
// KeePassXC (`keepassxc-cli` / `keepassxc-proxy`) adapter
// ---------------------------------------------------------------------------

/// Local KeePassXC adapter supporting `keepassxc-proxy` socket detection and `keepassxc-cli`.
#[derive(Clone, Debug)]
pub struct KeePassXcBackend {
    cli_binary: PathBuf,
    proxy_binary: PathBuf,
    database_path: Option<PathBuf>,
    proxy_socket_override: Option<PathBuf>,
}

impl Default for KeePassXcBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl KeePassXcBackend {
    #[must_use]
    pub fn new() -> Self {
        Self {
            cli_binary: PathBuf::from("keepassxc-cli"),
            proxy_binary: PathBuf::from("keepassxc-proxy"),
            database_path: None,
            proxy_socket_override: None,
        }
    }

    #[must_use]
    pub fn with_cli_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.cli_binary = binary.into();
        self
    }

    #[must_use]
    pub fn with_database(mut self, db_path: impl Into<PathBuf>) -> Self {
        self.database_path = Some(db_path.into());
        self
    }

    #[must_use]
    pub fn with_proxy_socket(mut self, sock: impl Into<PathBuf>) -> Self {
        self.proxy_socket_override = Some(sock.into());
        self
    }

    /// Detect the standard Linux KeePassXC browser-integration Unix socket if present.
    #[must_use]
    pub fn detect_proxy_socket(&self) -> Option<PathBuf> {
        if let Some(custom) = &self.proxy_socket_override {
            return custom.exists().then(|| custom.clone());
        }
        let mut candidates = Vec::new();
        if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
            let rt = PathBuf::from(runtime_dir);
            candidates.push(rt.join("org.keepassxc.KeePassXC.BrowserServer"));
            candidates.push(
                rt.join("app")
                    .join("org.keepassxc.KeePassXC")
                    .join("org.keepassxc.KeePassXC.BrowserServer"),
            );
        }
        candidates.push(PathBuf::from("/tmp/kpxc_server"));
        candidates.into_iter().find(|p| p.exists())
    }
}

impl VaultBackend for KeePassXcBackend {
    fn kind(&self) -> VaultBackendKind {
        VaultBackendKind::KeePassXc
    }

    fn name(&self) -> &str {
        "keepassxc"
    }

    fn status(&self) -> BackendStatus {
        let cli_path = find_executable(&self.cli_binary);
        let proxy_path = find_executable(&self.proxy_binary);
        let socket_path = self.detect_proxy_socket();

        if socket_path.is_some() {
            return BackendStatus {
                kind: self.kind(),
                name: self.name().to_owned(),
                availability: BackendAvailability::Ready,
                binary_path: proxy_path.or(cli_path),
                socket_path,
                detail: Some("keepassxc-proxy browser socket detected".to_owned()),
            };
        }

        if let Some(cli) = cli_path {
            return BackendStatus {
                kind: self.kind(),
                name: self.name().to_owned(),
                availability: if self.database_path.as_ref().is_some_and(|p| p.exists()) {
                    BackendAvailability::Locked
                } else {
                    BackendAvailability::Ready
                },
                binary_path: Some(cli),
                socket_path: None,
                detail: Some("keepassxc-cli available (no live proxy socket detected)".to_owned()),
            };
        }

        BackendStatus {
            kind: self.kind(),
            name: self.name().to_owned(),
            availability: BackendAvailability::MissingBinary,
            binary_path: None,
            socket_path: None,
            detail: Some("neither keepassxc-cli nor keepassxc-proxy socket found".to_owned()),
        }
    }

    fn list_credentials(&self, query: &VaultQuery) -> Result<Vec<VaultCredential>, VaultError> {
        let Some(cli) = find_executable(&self.cli_binary) else {
            return Err(VaultError::BackendUnavailable {
                backend: self.name().to_owned(),
                detail: "`keepassxc-cli` not found in PATH".to_owned(),
            });
        };
        let Some(db) = &self.database_path else {
            return Err(VaultError::BackendUnavailable {
                backend: self.name().to_owned(),
                detail: "no KeePassXC `.kdbx` database path configured".to_owned(),
            });
        };
        let db_str = db.to_string_lossy().into_owned();
        let search_out = run_cli_capture(
            &cli,
            &[
                "search".to_owned(),
                "-q".to_owned(),
                db_str.clone(),
                query.registrable_domain.clone(),
            ],
            self.name(),
        )?;
        let mut results = Vec::new();
        for entry_path in search_out.lines().map(str::trim).filter(|s| !s.is_empty()) {
            let show_out = run_cli_capture(
                &cli,
                &[
                    "show".to_owned(),
                    "-q".to_owned(),
                    "-s".to_owned(),
                    db_str.clone(),
                    entry_path.to_owned(),
                ],
                self.name(),
            )?;
            if let Some(cred) = parse_keepassxc_show_output(entry_path, &show_out) {
                results.push(cred);
            }
        }
        Ok(results)
    }

    fn get_totp(&self, item_id: &str) -> Result<Option<TotpResult>, VaultError> {
        let Some(cli) = find_executable(&self.cli_binary) else {
            return Err(VaultError::BackendUnavailable {
                backend: self.name().to_owned(),
                detail: "`keepassxc-cli` not found in PATH".to_owned(),
            });
        };
        let Some(db) = &self.database_path else {
            return Err(VaultError::BackendUnavailable {
                backend: self.name().to_owned(),
                detail: "no KeePassXC `.kdbx` database path configured".to_owned(),
            });
        };
        let out = run_cli_capture(
            &cli,
            &[
                "show".to_owned(),
                "-q".to_owned(),
                "-t".to_owned(),
                db.to_string_lossy().into_owned(),
                item_id.to_owned(),
            ],
            self.name(),
        )?;
        let trimmed = out.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        Ok(Some(TotpResult {
            item_id: item_id.to_owned(),
            code: SecretString::new(trimmed),
            period_secs: 30,
            clipboard_clear: ClipboardAutoClear::default(),
        }))
    }
}

/// Parse key-value text output from `keepassxc-cli show -s <db> <entry>`.
#[must_use]
pub fn parse_keepassxc_show_output(entry_id: &str, raw: &str) -> Option<VaultCredential> {
    let mut title = entry_id.to_owned();
    let mut username = String::new();
    let mut password = String::new();
    let mut origins = Vec::new();
    let mut has_totp = false;

    for line in raw.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if key.eq_ignore_ascii_case("Title") && !val.is_empty() {
            title = val.to_owned();
        } else if key.eq_ignore_ascii_case("UserName") {
            username = val.to_owned();
        } else if key.eq_ignore_ascii_case("Password") {
            password = val.to_owned();
        } else if key.eq_ignore_ascii_case("URL") && !val.is_empty() {
            origins.push(val.to_owned());
        } else if key.eq_ignore_ascii_case("TOTP") && !val.is_empty() {
            has_totp = true;
        }
    }

    if username.is_empty() && password.is_empty() && origins.is_empty() {
        return None;
    }

    Some(VaultCredential {
        item_id: entry_id.to_owned(),
        title,
        username,
        password: SecretString::new(password),
        origins,
        has_totp,
        vault_name: Some("keepassxc".to_owned()),
    })
}

// ---------------------------------------------------------------------------
// Unix `pass` / `gopass` adapter
// ---------------------------------------------------------------------------

/// Variant selector for standard Unix password-store CLIs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassVariant {
    Pass,
    Gopass,
}

/// Local `pass` or `gopass` adapter (standard GPG/age Unix password store).
#[derive(Clone, Debug)]
pub struct PassBackend {
    variant: PassVariant,
    binary: PathBuf,
    store_dir: Option<PathBuf>,
}

impl PassBackend {
    #[must_use]
    pub fn pass() -> Self {
        Self {
            variant: PassVariant::Pass,
            binary: PathBuf::from("pass"),
            store_dir: None,
        }
    }

    #[must_use]
    pub fn gopass() -> Self {
        Self {
            variant: PassVariant::Gopass,
            binary: PathBuf::from("gopass"),
            store_dir: None,
        }
    }

    #[must_use]
    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = binary.into();
        self
    }

    #[must_use]
    pub fn with_store_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.store_dir = Some(dir.into());
        self
    }

    fn effective_store_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.store_dir {
            return Some(dir.clone());
        }
        if let Some(env_dir) = std::env::var_os("PASSWORD_STORE_DIR")
            && !env_dir.is_empty()
        {
            return Some(PathBuf::from(env_dir));
        }
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".password-store"))
    }
}

impl VaultBackend for PassBackend {
    fn kind(&self) -> VaultBackendKind {
        match self.variant {
            PassVariant::Pass => VaultBackendKind::Pass,
            PassVariant::Gopass => VaultBackendKind::Gopass,
        }
    }

    fn name(&self) -> &str {
        match self.variant {
            PassVariant::Pass => "pass",
            PassVariant::Gopass => "gopass",
        }
    }

    fn status(&self) -> BackendStatus {
        let Some(found) = find_executable(&self.binary) else {
            return BackendStatus {
                kind: self.kind(),
                name: self.name().to_owned(),
                availability: BackendAvailability::MissingBinary,
                binary_path: None,
                socket_path: None,
                detail: Some(format!("`{}` binary not found in PATH", self.name())),
            };
        };
        let store_exists = self.effective_store_dir().is_some_and(|d| d.is_dir());
        BackendStatus {
            kind: self.kind(),
            name: self.name().to_owned(),
            availability: if store_exists {
                BackendAvailability::Ready
            } else {
                BackendAvailability::Error {
                    message: "password store directory not initialized".to_owned(),
                }
            },
            binary_path: Some(found),
            socket_path: None,
            detail: self
                .effective_store_dir()
                .map(|d| format!("store: {}", d.display())),
        }
    }

    fn list_credentials(&self, query: &VaultQuery) -> Result<Vec<VaultCredential>, VaultError> {
        let Some(bin) = find_executable(&self.binary) else {
            return Err(VaultError::BackendUnavailable {
                backend: self.name().to_owned(),
                detail: format!("`{}` binary not found in PATH", self.name()),
            });
        };
        let entries = match self.variant {
            PassVariant::Gopass => {
                let raw =
                    run_cli_capture(&bin, &["ls".to_owned(), "--flat".to_owned()], self.name())?;
                raw.lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            }
            PassVariant::Pass => {
                let Some(dir) = self.effective_store_dir() else {
                    return Ok(Vec::new());
                };
                collect_pass_store_entries(&dir)
            }
        };

        let domain_lower = query.registrable_domain.to_ascii_lowercase();
        let mut results = Vec::new();
        for entry in entries {
            let lower = entry.to_ascii_lowercase();
            if !lower.contains(&domain_lower) && !lower.contains(&query.target_origin.host) {
                continue;
            }
            let show_args = match self.variant {
                PassVariant::Pass => vec!["show".to_owned(), entry.clone()],
                PassVariant::Gopass => vec!["show".to_owned(), "-n".to_owned(), entry.clone()],
            };
            let content = run_cli_capture(&bin, &show_args, self.name())?;
            if let Some(cred) = parse_pass_entry(&entry, &content) {
                results.push(cred);
            }
        }
        Ok(results)
    }

    fn get_totp(&self, item_id: &str) -> Result<Option<TotpResult>, VaultError> {
        let Some(bin) = find_executable(&self.binary) else {
            return Err(VaultError::BackendUnavailable {
                backend: self.name().to_owned(),
                detail: format!("`{}` binary not found in PATH", self.name()),
            });
        };
        let args = match self.variant {
            PassVariant::Pass => vec!["otp".to_owned(), item_id.to_owned()],
            PassVariant::Gopass => vec!["otp".to_owned(), "-o".to_owned(), item_id.to_owned()],
        };
        let out = run_cli_capture(&bin, &args, self.name())?;
        let trimmed = out.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        Ok(Some(TotpResult {
            item_id: item_id.to_owned(),
            code: SecretString::new(trimmed),
            period_secs: 30,
            clipboard_clear: ClipboardAutoClear::default(),
        }))
    }
}

/// Parse a standard Unix `pass` / `gopass` decrypted entry body.
///
/// Format:
/// - Line 1: password
/// - Following lines: `username:` / `user:` / `login:`, `url:` / `uri:`, `otpauth://...`
#[must_use]
pub fn parse_pass_entry(entry_name: &str, content: &str) -> Option<VaultCredential> {
    let mut lines = content.lines();
    let password = lines.next()?.to_owned();
    let mut username = String::new();
    let mut origins = Vec::new();
    let mut has_totp = false;

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("otpauth://") {
            has_totp = true;
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("username")
                || key.eq_ignore_ascii_case("user")
                || key.eq_ignore_ascii_case("login")
            {
                username = val.to_owned();
            } else if (key.eq_ignore_ascii_case("url") || key.eq_ignore_ascii_case("uri"))
                && !val.is_empty()
            {
                origins.push(val.to_owned());
            } else if key.eq_ignore_ascii_case("totp") && !val.is_empty() {
                has_totp = true;
            }
        }
    }

    // If no explicit `url:` line was set, infer host hint from the first path segment
    // when it looks like a domain (e.g. `github.com/alice`).
    if origins.is_empty()
        && let Some(first_seg) = entry_name.split('/').next()
        && first_seg.contains('.')
    {
        origins.push(first_seg.to_owned());
    }
    if username.is_empty()
        && let Some((_, leaf)) = entry_name.rsplit_once('/')
        && !leaf.is_empty()
    {
        username = leaf.to_owned();
    }

    Some(VaultCredential {
        item_id: entry_name.to_owned(),
        title: entry_name.to_owned(),
        username,
        password: SecretString::new(password),
        origins,
        has_totp,
        vault_name: Some("pass".to_owned()),
    })
}

fn collect_pass_store_entries(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    collect_pass_recursive(root, root, &mut out);
    out.sort();
    out
}

fn collect_pass_recursive(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && name.starts_with('.')
        {
            continue;
        }
        if path.is_dir() {
            collect_pass_recursive(root, &path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("gpg")
            && let Ok(rel) = path.strip_prefix(root)
        {
            let stem = rel.with_extension("");
            out.push(stem.to_string_lossy().replace('\\', "/"));
        }
    }
}

// ---------------------------------------------------------------------------
// Deterministic MockVaultBackend (for pure-Rust unit tests)
// ---------------------------------------------------------------------------

/// Deterministic in-memory [`VaultBackend`] for unit and integration tests.
///
/// Never touches disk, environment variables, or subprocesses.
#[derive(Clone, Debug)]
pub struct MockVaultBackend {
    kind: VaultBackendKind,
    name: String,
    locked: bool,
    unavailable_reason: Option<String>,
    credentials: Vec<VaultCredential>,
    totp_codes: BTreeMap<String, String>,
    clear_clipboard_secs: u64,
}

impl Default for MockVaultBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MockVaultBackend {
    #[must_use]
    pub fn new() -> Self {
        Self {
            kind: VaultBackendKind::Bitwarden,
            name: "mock-vault".to_owned(),
            locked: false,
            unavailable_reason: None,
            credentials: Vec::new(),
            totp_codes: BTreeMap::new(),
            clear_clipboard_secs: DEFAULT_CLEAR_CLIPBOARD_SECS,
        }
    }

    #[must_use]
    pub fn with_kind(mut self, kind: VaultBackendKind) -> Self {
        self.kind = kind;
        self
    }

    #[must_use]
    pub fn with_credential(mut self, cred: VaultCredential) -> Self {
        self.credentials.push(cred);
        self
    }

    #[must_use]
    pub fn with_totp(mut self, item_id: impl Into<String>, code: impl Into<String>) -> Self {
        self.totp_codes.insert(item_id.into(), code.into());
        self
    }

    #[must_use]
    pub fn with_locked(mut self, locked: bool) -> Self {
        self.locked = locked;
        self
    }

    #[must_use]
    pub fn with_unavailable(mut self, reason: impl Into<String>) -> Self {
        self.unavailable_reason = Some(reason.into());
        self
    }

    #[must_use]
    pub fn with_clear_clipboard_secs(mut self, secs: u64) -> Self {
        self.clear_clipboard_secs = secs;
        self
    }
}

impl VaultBackend for MockVaultBackend {
    fn kind(&self) -> VaultBackendKind {
        self.kind
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn status(&self) -> BackendStatus {
        let availability = if let Some(reason) = &self.unavailable_reason {
            BackendAvailability::Error {
                message: reason.clone(),
            }
        } else if self.locked {
            BackendAvailability::Locked
        } else {
            BackendAvailability::Ready
        };
        BackendStatus {
            kind: self.kind,
            name: self.name.clone(),
            availability,
            binary_path: None,
            socket_path: None,
            detail: Some("deterministic in-memory mock backend".to_owned()),
        }
    }

    fn list_credentials(&self, _query: &VaultQuery) -> Result<Vec<VaultCredential>, VaultError> {
        if let Some(reason) = &self.unavailable_reason {
            return Err(VaultError::BackendUnavailable {
                backend: self.name.clone(),
                detail: reason.clone(),
            });
        }
        if self.locked {
            return Err(VaultError::BackendLocked {
                backend: self.name.clone(),
            });
        }
        // Intentionally return all seeded credentials so `VaultBridge` + `OriginMatcher`
        // proves it strictly filters out mismatched/evil origins!
        Ok(self.credentials.clone())
    }

    fn get_totp(&self, item_id: &str) -> Result<Option<TotpResult>, VaultError> {
        if let Some(reason) = &self.unavailable_reason {
            return Err(VaultError::BackendUnavailable {
                backend: self.name.clone(),
                detail: reason.clone(),
            });
        }
        if self.locked {
            return Err(VaultError::BackendLocked {
                backend: self.name.clone(),
            });
        }
        Ok(self.totp_codes.get(item_id).map(|code| TotpResult {
            item_id: item_id.to_owned(),
            code: SecretString::new(code.clone()),
            period_secs: 30,
            clipboard_clear: ClipboardAutoClear {
                clear_after_secs: self.clear_clipboard_secs,
                trigger: ClipboardAutoClear::default().trigger,
            },
        }))
    }
}

// ---------------------------------------------------------------------------
// Internal CLI helpers
// ---------------------------------------------------------------------------

pub(crate) fn find_executable_in_dirs(binary: &Path, dirs: &[PathBuf]) -> Option<PathBuf> {
    if binary.is_absolute() || binary.components().count() > 1 {
        return is_executable_file(binary).then(|| binary.to_path_buf());
    }
    for dir in dirs {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

pub(crate) fn find_executable(binary: &Path) -> Option<PathBuf> {
    let dirs = env_path_dirs();
    find_executable_in_dirs(binary, &dirs)
}

pub(crate) fn env_path_dirs() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|raw| std::env::split_paths(&raw).collect())
        .unwrap_or_default()
}

pub(crate) fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn run_cli_capture(bin: &Path, args: &[String], backend_name: &str) -> Result<String, VaultError> {
    let output =
        Command::new(bin)
            .args(args)
            .output()
            .map_err(|err| VaultError::CommandFailed {
                program: bin.display().to_string(),
                detail: err.to_string(),
            })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if stderr.to_ascii_lowercase().contains("locked")
            || stderr.to_ascii_lowercase().contains("not signed in")
        {
            return Err(VaultError::BackendLocked {
                backend: backend_name.to_owned(),
            });
        }
        return Err(VaultError::CommandFailed {
            program: bin.display().to_string(),
            detail: if stderr.is_empty() {
                format!("exited with status {}", output.status)
            } else {
                stderr
            },
        });
    }
    String::from_utf8(output.stdout).map_err(|err| VaultError::ParseError {
        backend: backend_name.to_owned(),
        detail: err.to_string(),
    })
}

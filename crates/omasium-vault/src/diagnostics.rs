//! Read-only Linux host diagnostics for `omasium setup vault` and
//! `omasium auth passkey-check` (`BWB-1676`, `docs/auth-extensions.md` §2.3 & §4).
//!
//! Strictly read-only: NEVER invokes `sudo`, NEVER mutates `/etc`, and NEVER
//! modifies device permissions.

use crate::backend::{env_path_dirs, find_executable_in_dirs, is_executable_file};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

/// Known MV3 password-manager Chrome Web Store extension IDs capable of Main World passkeys.
const KNOWN_PASSKEY_EXTENSION_IDS: &[(&str, &str)] = &[
    ("aeblfdkhhhdcdjpifhhbdiojplfjncoa", "1Password"),
    ("dppgdflldadfcdiamlkebloendnbcbbc", "1Password Nightly"),
    ("nngceckbapebfimnlniiiahkandclblb", "Bitwarden"),
    ("ghmbeldphafepmbegfdlkpapadhbakde", "Proton Pass"),
    ("oboonakemofpalcgghocfoadofidjkkk", "KeePassXC-Browser"),
    ("fdjamakpfbbddfjaooikfcpapjohcfmg", "Dashlane"),
    ("fooolghllnmhmmndgjiamiiodkpenpbb", "NordPass"),
];

/// Known Linux native-messaging host identifiers for desktop password managers.
const KNOWN_NATIVE_HOST_MANAGERS: &[(&str, &str)] = &[
    ("com.1password.1password", "1Password Desktop"),
    ("com.8bit.bitwarden", "Bitwarden Desktop"),
    ("org.keepassxc.keepassxc_browser", "KeePassXC"),
];

// ---------------------------------------------------------------------------
// 1. `omasium setup vault` diagnostics
// ---------------------------------------------------------------------------

/// Injectable filesystem paths inspected read-only by [`inspect_vault_setup`].
#[derive(Clone, Debug)]
pub struct VaultSetupPaths {
    pub omasium_native_hosts_dir: PathBuf,
    pub system_native_hosts_dir: PathBuf,
    pub chromium_native_hosts_dir: PathBuf,
    pub read_chromium_native_hosts: bool,
    pub onepassword_allowlist_path: PathBuf,
    pub search_path_dirs: Vec<PathBuf>,
}

impl VaultSetupPaths {
    /// Resolve default Linux/Omarchy paths for the current user (read-only).
    #[must_use]
    pub fn system_default() -> Self {
        let config_root = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| PathBuf::from(".config"));

        Self {
            omasium_native_hosts_dir: config_root.join("omasium").join("NativeMessagingHosts"),
            system_native_hosts_dir: PathBuf::from("/etc/omasium/native-messaging-hosts"),
            chromium_native_hosts_dir: config_root.join("chromium").join("NativeMessagingHosts"),
            read_chromium_native_hosts: true,
            onepassword_allowlist_path: PathBuf::from("/etc/1password/custom_allowed_browsers"),
            search_path_dirs: env_path_dirs(),
        }
    }
}

/// Parsed native-messaging host manifest entry (`*.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeMessagingManifestInfo {
    pub file_name: String,
    pub path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_binary: Option<PathBuf>,
    pub host_binary_executable: bool,
    pub allowed_origins: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub known_manager: Option<String>,
    pub valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parse_error: Option<String>,
}

/// Inspection summary for one `NativeMessagingHosts` directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeHostDirReport {
    pub label: String,
    pub dir: PathBuf,
    pub exists: bool,
    pub enabled: bool,
    pub manifests: Vec<NativeMessagingManifestInfo>,
}

/// Inspection summary for `/etc/1password/custom_allowed_browsers`
/// (must be `root:root`, mode `0755`, and list both `omasium` and `omasium-cef`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnePasswordAllowlistReport {
    pub path: PathBuf,
    pub exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_uid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_gid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode_octal: Option<String>,
    pub ownership_ok: bool,
    pub mode_ok: bool,
    pub has_omasium_entry: bool,
    pub has_omasium_cef_entry: bool,
    pub entries: Vec<String>,
    pub ready: bool,
    pub issues: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manual_setup_hint: Option<String>,
}

/// Presence check for a local vault CLI or desktop binary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliToolStatus {
    pub name: String,
    pub backend_hint: String,
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

/// Full read-only report backing `omasium setup vault [--json]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultSetupReport {
    pub read_only: bool,
    pub native_messaging_dirs: Vec<NativeHostDirReport>,
    pub onepassword_allowlist: OnePasswordAllowlistReport,
    pub installed_clis: Vec<CliToolStatus>,
    pub recommendations: Vec<String>,
}

impl VaultSetupReport {
    /// Render a concise human-readable terminal report (never invokes `sudo`).
    #[must_use]
    pub fn format_human(&self) -> String {
        let mut out = String::new();
        writeln!(
            out,
            "Omasium Vault & Native Messaging Setup (read-only check)"
        )
        .ok();
        writeln!(
            out,
            "--------------------------------------------------------"
        )
        .ok();

        writeln!(out, "\nNativeMessagingHosts directories:").ok();
        for dir in &self.native_messaging_dirs {
            let state = if !dir.enabled {
                "disabled"
            } else if dir.exists {
                "present"
            } else {
                "missing"
            };
            writeln!(
                out,
                "  [{}] {} ({}) — {} manifest(s)",
                state,
                dir.dir.display(),
                dir.label,
                dir.manifests.len()
            )
            .ok();
            for m in &dir.manifests {
                let status = if m.valid && m.host_binary_executable {
                    "ok"
                } else if !m.valid {
                    "invalid"
                } else {
                    "missing-binary"
                };
                let name = m.host_name.as_deref().unwrap_or(&m.file_name);
                writeln!(out, "    - [{status}] {name}").ok();
            }
        }

        writeln!(out, "\n1Password Linux browser allowlist:").ok();
        let op = &self.onepassword_allowlist;
        let op_status = if op.ready { "ready" } else { "needs-setup" };
        writeln!(out, "  [{}] {}", op_status, op.path.display()).ok();
        if op.exists {
            writeln!(
                out,
                "    owner={}:{} (ok={}) mode={} (ok={}) omasium={} omasium-cef={}",
                op.owner_uid
                    .map_or_else(|| "?".to_owned(), |u| u.to_string()),
                op.owner_gid
                    .map_or_else(|| "?".to_owned(), |g| g.to_string()),
                op.ownership_ok,
                op.mode_octal.as_deref().unwrap_or("?"),
                op.mode_ok,
                op.has_omasium_entry,
                op.has_omasium_cef_entry
            )
            .ok();
        }
        for issue in &op.issues {
            writeln!(out, "    ! {issue}").ok();
        }
        if let Some(hint) = &op.manual_setup_hint {
            writeln!(
                out,
                "    Manual one-time setup (never run automatically):\n    {hint}"
            )
            .ok();
        }

        writeln!(out, "\nLocal vault CLI bridges:").ok();
        for cli in &self.installed_clis {
            let tag = if cli.found { "found" } else { "absent" };
            let loc = cli
                .path
                .as_ref()
                .map_or_else(String::new, |p| format!(" -> {}", p.display()));
            writeln!(out, "  [{tag}] {} ({}){loc}", cli.name, cli.backend_hint).ok();
        }

        if !self.recommendations.is_empty() {
            writeln!(out, "\nRecommendations:").ok();
            for rec in &self.recommendations {
                writeln!(out, "  - {rec}").ok();
            }
        }
        out
    }
}

/// Inspect NativeMessagingHosts, `/etc/1password/custom_allowed_browsers`, and installed
/// vault CLIs in strictly read-only mode (`omasium setup vault`).
#[must_use]
pub fn inspect_vault_setup(paths: &VaultSetupPaths) -> VaultSetupReport {
    let native_messaging_dirs = vec![
        inspect_native_hosts_dir("omasium-user", &paths.omasium_native_hosts_dir, true),
        inspect_native_hosts_dir("omasium-system", &paths.system_native_hosts_dir, true),
        inspect_native_hosts_dir(
            "chromium-fallback",
            &paths.chromium_native_hosts_dir,
            paths.read_chromium_native_hosts,
        ),
    ];

    let onepassword_allowlist = inspect_onepassword_allowlist(&paths.onepassword_allowlist_path);

    let cli_specs = [
        ("op", "1password"),
        ("rbw", "bitwarden"),
        ("keepassxc-cli", "keepassxc"),
        ("keepassxc-proxy", "keepassxc-browser"),
        ("pass", "pass"),
        ("gopass", "gopass"),
        ("1password", "1password-desktop"),
        ("keepassxc", "keepassxc-desktop"),
    ];

    let installed_clis: Vec<CliToolStatus> = cli_specs
        .into_iter()
        .map(|(name, backend_hint)| {
            let found_path = find_executable_in_dirs(Path::new(name), &paths.search_path_dirs);
            CliToolStatus {
                name: name.to_owned(),
                backend_hint: backend_hint.to_owned(),
                found: found_path.is_some(),
                path: found_path,
            }
        })
        .collect();

    let mut recommendations = Vec::new();
    let has_1password = installed_clis
        .iter()
        .any(|c| (c.name == "1password" || c.name == "op") && c.found);
    if has_1password && !onepassword_allowlist.ready {
        recommendations.push(format!(
            "Configure {} (root:root, mode 0755) containing `omasium` and `omasium-cef` for 1Password desktop unlock.",
            onepassword_allowlist.path.display()
        ));
    }
    let total_manifests: usize = native_messaging_dirs
        .iter()
        .filter(|d| d.enabled)
        .map(|d| d.manifests.len())
        .sum();
    let any_cli = installed_clis.iter().any(|c| {
        matches!(
            c.name.as_str(),
            "op" | "rbw" | "keepassxc-cli" | "pass" | "gopass"
        ) && c.found
    });
    if total_manifests == 0 && !any_cli {
        recommendations.push(
            "No password-manager native messaging manifests or local vault CLIs detected; install a Tier 1 extension or a local CLI (`op`, `rbw`, `keepassxc-cli`, `pass`, or `gopass`)."
                .to_owned(),
        );
    }

    VaultSetupReport {
        read_only: true,
        native_messaging_dirs,
        onepassword_allowlist,
        installed_clis,
        recommendations,
    }
}

fn inspect_native_hosts_dir(label: &str, dir: &Path, enabled: bool) -> NativeHostDirReport {
    let exists = dir.is_dir();
    if !exists || !enabled {
        return NativeHostDirReport {
            label: label.to_owned(),
            dir: dir.to_path_buf(),
            exists,
            enabled,
            manifests: Vec::new(),
        };
    }

    let mut manifests = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_owned();
            manifests.push(parse_native_messaging_manifest(&file_name, &path));
        }
    }
    manifests.sort_by(|a, b| a.file_name.cmp(&b.file_name));

    NativeHostDirReport {
        label: label.to_owned(),
        dir: dir.to_path_buf(),
        exists,
        enabled,
        manifests,
    }
}

fn parse_native_messaging_manifest(file_name: &str, path: &Path) -> NativeMessagingManifestInfo {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) => {
            return NativeMessagingManifestInfo {
                file_name: file_name.to_owned(),
                path: path.to_path_buf(),
                host_name: None,
                host_binary: None,
                host_binary_executable: false,
                allowed_origins: Vec::new(),
                known_manager: None,
                valid: false,
                parse_error: Some(err.to_string()),
            };
        }
    };

    let val: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            return NativeMessagingManifestInfo {
                file_name: file_name.to_owned(),
                path: path.to_path_buf(),
                host_name: None,
                host_binary: None,
                host_binary_executable: false,
                allowed_origins: Vec::new(),
                known_manager: None,
                valid: false,
                parse_error: Some(err.to_string()),
            };
        }
    };

    let host_name = val.get("name").and_then(Value::as_str).map(str::to_owned);
    let host_binary = val.get("path").and_then(Value::as_str).map(PathBuf::from);
    let host_type = val.get("type").and_then(Value::as_str);
    let allowed_origins: Vec<String> = val
        .get("allowed_origins")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();

    let host_binary_executable = host_binary.as_deref().is_some_and(is_executable_file);
    let known_manager = host_name.as_deref().and_then(|name| {
        KNOWN_NATIVE_HOST_MANAGERS
            .iter()
            .find(|(id, _)| *id == name)
            .map(|(_, label)| (*label).to_owned())
    });

    let valid = host_name.is_some()
        && host_binary.is_some()
        && host_type == Some("stdio")
        && !allowed_origins.is_empty();
    let parse_error = if valid {
        None
    } else {
        Some(
            "manifest missing required native-messaging fields (`name`, `path`, `type=\"stdio\"`, `allowed_origins`)"
                .to_owned(),
        )
    };

    NativeMessagingManifestInfo {
        file_name: file_name.to_owned(),
        path: path.to_path_buf(),
        host_name,
        host_binary,
        host_binary_executable,
        allowed_origins,
        known_manager,
        valid,
        parse_error,
    }
}

/// Read-only inspection of `/etc/1password/custom_allowed_browsers`.
#[must_use]
pub fn inspect_onepassword_allowlist(path: &Path) -> OnePasswordAllowlistReport {
    let Ok(meta) = fs::metadata(path) else {
        return evaluate_onepassword_allowlist(path, false, None, None, None, None);
    };

    #[cfg(unix)]
    let (uid, gid, mode_bits) = {
        use std::os::unix::fs::MetadataExt;
        (
            Some(meta.uid()),
            Some(meta.gid()),
            Some(meta.mode() & 0o777),
        )
    };
    #[cfg(not(unix))]
    let (uid, gid, mode_bits) = (None, None, None);

    let content = fs::read_to_string(path).ok();
    evaluate_onepassword_allowlist(path, true, uid, gid, mode_bits, content.as_deref())
}

/// Pure policy evaluator for `/etc/1password/custom_allowed_browsers` (testable without root).
///
/// 1Password on Linux requires `root:root`, mode `0755`, containing both `omasium`
/// and `omasium-cef` (`docs/auth-extensions.md` §2.3).
#[must_use]
pub fn evaluate_onepassword_allowlist(
    path: &Path,
    exists: bool,
    owner_uid: Option<u32>,
    owner_gid: Option<u32>,
    mode_bits: Option<u32>,
    content: Option<&str>,
) -> OnePasswordAllowlistReport {
    let manual_cmd = format!(
        "sudo install -d -o root -g root -m 0755 /etc/1password && printf 'omasium\\nomasium-cef\\n' | sudo tee {} >/dev/null && sudo chown root:root {} && sudo chmod 0755 {}",
        path.display(),
        path.display(),
        path.display()
    );

    if !exists {
        return OnePasswordAllowlistReport {
            path: path.to_path_buf(),
            exists: false,
            owner_uid: None,
            owner_gid: None,
            mode_octal: None,
            ownership_ok: false,
            mode_ok: false,
            has_omasium_entry: false,
            has_omasium_cef_entry: false,
            entries: Vec::new(),
            ready: false,
            issues: vec![format!("file '{}' does not exist", path.display())],
            manual_setup_hint: Some(manual_cmd),
        };
    }

    let ownership_ok = owner_uid == Some(0) && owner_gid == Some(0);
    let mode_ok = mode_bits == Some(0o755);
    let mode_octal = mode_bits.map(|m| format!("{m:04o}"));

    let entries: Vec<String> = content
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect();

    let has_omasium_entry = entries.iter().any(|e| e == "omasium");
    let has_omasium_cef_entry = entries.iter().any(|e| e == "omasium-cef");

    let mut issues = Vec::new();
    if !ownership_ok {
        issues.push(format!(
            "expected owner root:root (0:0), found {}:{}",
            owner_uid.map_or_else(|| "?".to_owned(), |u| u.to_string()),
            owner_gid.map_or_else(|| "?".to_owned(), |g| g.to_string())
        ));
    }
    if !mode_ok {
        issues.push(format!(
            "expected file mode 0755, found {}",
            mode_octal.as_deref().unwrap_or("?")
        ));
    }
    if content.is_none() {
        issues.push("file exists but could not be read".to_owned());
    }
    if !has_omasium_entry {
        issues.push("missing `omasium` binary entry".to_owned());
    }
    if !has_omasium_cef_entry {
        issues.push("missing `omasium-cef` helper entry".to_owned());
    }

    let ready = ownership_ok && mode_ok && has_omasium_entry && has_omasium_cef_entry;
    OnePasswordAllowlistReport {
        path: path.to_path_buf(),
        exists: true,
        owner_uid,
        owner_gid,
        mode_octal,
        ownership_ok,
        mode_ok,
        has_omasium_entry,
        has_omasium_cef_entry,
        entries,
        ready,
        issues,
        manual_setup_hint: (!ready).then_some(manual_cmd),
    }
}

// ---------------------------------------------------------------------------
// 2. `omasium auth passkey-check` diagnostics
// ---------------------------------------------------------------------------

/// Injectable Linux host paths inspected read-only by [`inspect_passkey_environment`].
#[derive(Clone, Debug)]
pub struct PasskeyCheckPaths {
    pub dev_dir: PathBuf,
    pub sys_hidraw_dir: PathBuf,
    pub sys_bluetooth_dir: PathBuf,
    pub dbus_system_socket: PathBuf,
    pub proc_dir: PathBuf,
    pub profiles_dir: PathBuf,
    pub search_path_dirs: Vec<PathBuf>,
}

impl PasskeyCheckPaths {
    #[must_use]
    pub fn system_default() -> Self {
        let data_root = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share"))
            })
            .unwrap_or_else(|| PathBuf::from(".local/share"));

        Self {
            dev_dir: PathBuf::from("/dev"),
            sys_hidraw_dir: PathBuf::from("/sys/class/hidraw"),
            sys_bluetooth_dir: PathBuf::from("/sys/class/bluetooth"),
            dbus_system_socket: PathBuf::from("/run/dbus/system_bus_socket"),
            proc_dir: PathBuf::from("/proc"),
            profiles_dir: data_root.join("omasium").join("profiles"),
            search_path_dirs: env_path_dirs(),
        }
    }
}

/// Inspected `/dev/hidraw*` device entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HidrawDeviceInfo {
    pub name: String,
    pub path: PathBuf,
    pub readable: bool,
    pub writable: bool,
    pub accessible: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hid_name: Option<String>,
    pub likely_fido: bool,
}

/// Hardware FIDO2 `/dev/hidraw*` diagnostic section.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HidrawReport {
    pub devices: Vec<HidrawDeviceInfo>,
    pub total_count: usize,
    pub accessible_count: usize,
    pub likely_fido_count: usize,
    pub notes: Vec<String>,
}

/// BlueZ / D-Bus hybrid QR passkey (caBLE v2) diagnostic section.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BluezReport {
    pub dbus_socket_present: bool,
    pub adapters: Vec<String>,
    pub bluetoothd_running: bool,
    pub bluetoothctl_found: bool,
    /// True if any adapter is on. None means the power state is unknown.
    #[serde(default)]
    pub powered: Option<bool>,
    pub ready: bool,
    pub notes: Vec<String>,
}

impl BluezReport {
    pub fn phone_hint(&self) -> &'static str {
        if !self.dbus_socket_present || !self.bluetoothd_running {
            "Phone passkeys need the system Bluetooth service running."
        } else if self.adapters.is_empty() {
            "No Bluetooth adapter found. Connect one or use a security key."
        } else {
            match self.powered {
                Some(false) => "Turn on Bluetooth here, then request a new passkey code.",
                Some(true) => "Bluetooth is on. Keep your phone nearby with Bluetooth enabled.",
                None => "Check Bluetooth on both devices, then scan a fresh code.",
            }
        }
    }
}

/// Check only the Bluetooth transport, without enumerating credentials or profiles.
/// Run on a background thread. No service is started and no settings are changed.
pub fn phone_bluetooth() -> BluezReport {
    let paths = PasskeyCheckPaths::system_default();
    inspect_bluez(
        &paths.dbus_system_socket,
        &paths.sys_bluetooth_dir,
        &paths.proc_dir,
        &paths.search_path_dirs,
    )
}

/// Static MV3 extension manifest scan entry (`"world": "MAIN"` detection).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannedExtension {
    pub profile: String,
    pub extension_id: String,
    pub version: String,
    pub name: String,
    pub manifest_version: Option<u64>,
    pub manifest_path: PathBuf,
    pub enabled: bool,
    pub has_main_world_script: bool,
    pub main_world_matches: Vec<String>,
    pub passkey_capable: bool,
}

/// Detected dual-passkey-extension Main World hook conflict within a single profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyConflict {
    pub profile: String,
    pub conflicting_extensions: Vec<String>,
    pub conflicting_names: Vec<String>,
    pub message: String,
}

/// Profile extension manifest conflict scan summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyExtensionScanReport {
    pub profiles_scanned: usize,
    pub extensions: Vec<ScannedExtension>,
    pub conflicts: Vec<PasskeyConflict>,
}

/// Overall Linux passkey environment readiness status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PasskeyReadiness {
    Ready,
    ReadyWithWarnings,
    ConflictDetected,
    ActionRequired,
}

/// Full read-only report backing `omasium auth passkey-check [--json]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyCheckReport {
    pub readiness: PasskeyReadiness,
    pub hidraw: HidrawReport,
    pub bluez: BluezReport,
    pub extensions: PasskeyExtensionScanReport,
    pub recommendations: Vec<String>,
}

impl PasskeyCheckReport {
    /// Render a concise human-readable terminal report.
    #[must_use]
    pub fn format_human(&self) -> String {
        let mut out = String::new();
        writeln!(
            out,
            "Omasium Linux Passkey & WebAuthn Check ({:?})",
            self.readiness
        )
        .ok();
        writeln!(out, "--------------------------------------------------").ok();

        writeln!(
            out,
            "\nHardware FIDO2 (/dev/hidraw*): {} device(s), {} accessible, {} likely FIDO2",
            self.hidraw.total_count, self.hidraw.accessible_count, self.hidraw.likely_fido_count
        )
        .ok();
        for dev in &self.hidraw.devices {
            let perm = if dev.accessible { "rw-ok" } else { "no-rw" };
            let fido = if dev.likely_fido { " [FIDO2]" } else { "" };
            let name_suffix = dev
                .hid_name
                .as_deref()
                .map_or_else(String::new, |n| format!(" ({n})"));
            writeln!(
                out,
                "  - [{perm}] {}{name_suffix}{fido}",
                dev.path.display()
            )
            .ok();
        }
        for note in &self.hidraw.notes {
            writeln!(out, "  ! {note}").ok();
        }

        writeln!(
            out,
            "\nBlueZ / Hybrid QR (caBLE v2): ready={}, dbus={}, bluetoothd={}, adapters={}",
            self.bluez.ready,
            self.bluez.dbus_socket_present,
            self.bluez.bluetoothd_running,
            if self.bluez.adapters.is_empty() {
                "none".to_owned()
            } else {
                self.bluez.adapters.join(", ")
            }
        )
        .ok();
        for note in &self.bluez.notes {
            writeln!(out, "  ! {note}").ok();
        }

        writeln!(
            out,
            "\nMV3 Main World Passkey Extensions: {} profile(s) scanned, {} extension(s), {} conflict(s)",
            self.extensions.profiles_scanned,
            self.extensions.extensions.len(),
            self.extensions.conflicts.len()
        )
        .ok();
        for ext in &self.extensions.extensions {
            let state = if !ext.enabled {
                "disabled"
            } else if ext.passkey_capable {
                "passkey-main-world"
            } else if ext.has_main_world_script {
                "main-world"
            } else {
                "isolated"
            };
            writeln!(
                out,
                "  - [{}] {} ({} / {})",
                state, ext.name, ext.profile, ext.extension_id
            )
            .ok();
        }
        for conflict in &self.extensions.conflicts {
            writeln!(
                out,
                "  ! CONFLICT [{}]: {}",
                conflict.profile, conflict.message
            )
            .ok();
        }

        if !self.recommendations.is_empty() {
            writeln!(out, "\nRecommendations:").ok();
            for rec in &self.recommendations {
                writeln!(out, "  - {rec}").ok();
            }
        }
        out
    }
}

/// Run strictly read-only Linux passkey environment diagnostics (`omasium auth passkey-check`).
#[must_use]
pub fn inspect_passkey_environment(paths: &PasskeyCheckPaths) -> PasskeyCheckReport {
    let hidraw = inspect_hidraw(&paths.dev_dir, &paths.sys_hidraw_dir);
    let bluez = inspect_bluez(
        &paths.dbus_system_socket,
        &paths.sys_bluetooth_dir,
        &paths.proc_dir,
        &paths.search_path_dirs,
    );
    let extensions = scan_passkey_extension_conflicts(&paths.profiles_dir);

    let mut recommendations = Vec::new();
    for conflict in &extensions.conflicts {
        recommendations.push(conflict.message.clone());
    }
    if hidraw.total_count > 0 && hidraw.accessible_count == 0 {
        recommendations.push(
            "Install libfido2/fido2-udev rules so your user has read/write access to `/dev/hidraw*` security keys."
                .to_owned(),
        );
    }
    if !bluez.ready {
        recommendations.push(bluez.phone_hint().to_owned());
    }

    let has_passkey_extension = extensions
        .extensions
        .iter()
        .any(|e| e.enabled && e.passkey_capable);

    let readiness = if !extensions.conflicts.is_empty() {
        PasskeyReadiness::ConflictDetected
    } else if hidraw.accessible_count == 0 && !bluez.ready && !has_passkey_extension {
        PasskeyReadiness::ActionRequired
    } else if !recommendations.is_empty() {
        PasskeyReadiness::ReadyWithWarnings
    } else {
        PasskeyReadiness::Ready
    };

    PasskeyCheckReport {
        readiness,
        hidraw,
        bluez,
        extensions,
        recommendations,
    }
}

fn inspect_hidraw(dev_dir: &Path, sys_hidraw_dir: &Path) -> HidrawReport {
    let mut devices = Vec::new();
    if let Ok(entries) = fs::read_dir(dev_dir) {
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !name.starts_with("hidraw") {
                continue;
            }
            let path = entry.path();
            let (readable, writable) = check_rw_access(&path);
            let accessible = readable && writable;
            let hid_name = read_hidraw_sysfs_name(sys_hidraw_dir, &name);
            let likely_fido = hid_name.as_deref().is_some_and(is_likely_fido_name);
            devices.push(HidrawDeviceInfo {
                name,
                path,
                readable,
                writable,
                accessible,
                hid_name,
                likely_fido,
            });
        }
    }
    devices.sort_by(|a, b| a.name.cmp(&b.name));

    let total_count = devices.len();
    let accessible_count = devices.iter().filter(|d| d.accessible).count();
    let likely_fido_count = devices.iter().filter(|d| d.likely_fido).count();

    let mut notes = Vec::new();
    if total_count == 0 {
        notes.push("No `/dev/hidraw*` devices currently attached.".to_owned());
    } else if accessible_count == 0 {
        notes.push(
            "Found `/dev/hidraw*` node(s) without user read/write permission (check udev FIDO2 rules)."
                .to_owned(),
        );
    }

    HidrawReport {
        devices,
        total_count,
        accessible_count,
        likely_fido_count,
        notes,
    }
}

fn check_rw_access(path: &Path) -> (bool, bool) {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
            return (false, false);
        };
        // SAFETY: `cpath` is a valid NUL-terminated path passed to POSIX `access(2)`.
        let r = unsafe { libc::access(cpath.as_ptr(), libc::R_OK) } == 0;
        let w = unsafe { libc::access(cpath.as_ptr(), libc::W_OK) } == 0;
        (r, w)
    }
    #[cfg(not(unix))]
    {
        let exists = path.exists();
        (exists, exists)
    }
}

fn read_hidraw_sysfs_name(sys_hidraw_dir: &Path, name: &str) -> Option<String> {
    let uevent_path = sys_hidraw_dir.join(name).join("device").join("uevent");
    let text = fs::read_to_string(uevent_path).ok()?;
    for line in text.lines() {
        if let Some(val) = line.strip_prefix("HID_NAME=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn is_likely_fido_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("fido")
        || lower.contains("u2f")
        || lower.contains("yubikey")
        || lower.contains("solokey")
        || lower.contains("nitrokey")
        || lower.contains("onlykey")
        || lower.contains("security key")
        || lower.contains("ctap")
        || lower.contains("titan")
}

fn adapter_power(adapter: &str, sys_dir: &Path) -> Option<bool> {
    if sys_dir != Path::new("/sys/class/bluetooth") {
        // Injected test paths must never query the host bus.
        return fs::read_to_string(sys_dir.join(adapter).join("powered"))
            .ok()?
            .trim()
            .parse()
            .ok();
    }
    let result = std::process::Command::new("/usr/bin/busctl")
        .args([
            "--system",
            "--auto-start=no",
            "--timeout=600ms",
            "get-property",
            "org.bluez",
            &format!("/org/bluez/{adapter}"),
            "org.bluez.Adapter1",
            "Powered",
        ])
        .output()
        .ok()?;
    if !result.status.success() {
        return None;
    }
    match result.stdout.trim_ascii() {
        b"b true" => Some(true),
        b"b false" => Some(false),
        _ => None,
    }
}

fn inspect_bluez(
    dbus_socket: &Path,
    sys_bluetooth_dir: &Path,
    proc_dir: &Path,
    search_path_dirs: &[PathBuf],
) -> BluezReport {
    let dbus_socket_present = dbus_socket.exists();
    let mut adapters = Vec::new();
    if let Ok(entries) = fs::read_dir(sys_bluetooth_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && name
                    .strip_prefix("hci")
                    .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
            {
                adapters.push(name.to_owned());
            }
        }
    }
    adapters.sort();

    let bluetoothd_running = detect_process_comm(proc_dir, "bluetoothd");
    let bluetoothctl_found =
        find_executable_in_dirs(Path::new("bluetoothctl"), search_path_dirs).is_some();

    let mut powered = None;
    if dbus_socket_present && bluetoothd_running && !adapters.is_empty() {
        // Bound time on machines with many adapters. One powered adapter is
        // enough. Report "off" only when every adapter was confirmed off.
        let mut unknown = adapters.len() > 4;
        powered = if adapters.iter().take(4).any(|adapter| {
            let power = adapter_power(adapter, sys_bluetooth_dir);
            unknown |= power.is_none();
            power == Some(true)
        }) {
            Some(true)
        } else if unknown {
            None
        } else {
            Some(false)
        };
    }
    let ready = powered == Some(true);
    let mut notes = Vec::new();
    if !dbus_socket_present {
        notes.push(format!(
            "System D-Bus socket '{}' not found.",
            dbus_socket.display()
        ));
    }
    if adapters.is_empty() {
        notes.push("No Bluetooth HCI adapter found under `/sys/class/bluetooth/`.".to_owned());
    }
    if !bluetoothd_running {
        notes.push("`bluetoothd` process does not appear to be running.".to_owned());
    }
    if dbus_socket_present && bluetoothd_running && !adapters.is_empty() {
        notes.push(
            match powered {
                Some(true) => "At least one Bluetooth adapter is powered on.",
                Some(false) => "All Bluetooth adapters are powered off.",
                None => "Could not read adapter power from BlueZ.",
            }
            .to_owned(),
        );
    }

    BluezReport {
        dbus_socket_present,
        adapters,
        bluetoothd_running,
        bluetoothctl_found,
        powered,
        ready,
        notes,
    }
}

fn detect_process_comm(proc_dir: &Path, target_comm: &str) -> bool {
    let Ok(entries) = fs::read_dir(proc_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let comm_path = entry.path().join("comm");
        if let Ok(comm) = fs::read_to_string(comm_path)
            && comm.trim() == target_comm
        {
            return true;
        }
    }
    false
}

/// Static `"world": "MAIN"` dual-passkey-extension manifest conflict scanner
/// (`docs/auth-extensions.md` §4.1, `BWB-1676`).
///
/// Scans `<profiles_dir>/<profile>/extensions/<extension-id>/<version>/manifest.json`
/// (and also `<profiles_dir>/<profile>/extensions/<extension-id>/manifest.json` if unversioned)
/// to detect when >1 enabled passkey-capable Main World extension is installed in the same profile.
#[must_use]
pub fn scan_passkey_extension_conflicts(profiles_dir: &Path) -> PasskeyExtensionScanReport {
    if !profiles_dir.is_dir() {
        return PasskeyExtensionScanReport {
            profiles_scanned: 0,
            extensions: Vec::new(),
            conflicts: Vec::new(),
        };
    }

    let mut profiles_scanned = 0usize;
    let mut extensions = Vec::new();

    if let Ok(profile_entries) = fs::read_dir(profiles_dir) {
        let mut profile_dirs: Vec<PathBuf> = profile_entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        profile_dirs.sort();

        for profile_dir in profile_dirs {
            let Some(profile_name) = profile_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let ext_root = profile_dir.join("extensions");
            if !ext_root.is_dir() {
                continue;
            }
            profiles_scanned += 1;

            let Ok(ext_entries) = fs::read_dir(&ext_root) else {
                continue;
            };
            let mut ext_dirs: Vec<PathBuf> = ext_entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            ext_dirs.sort();

            for ext_dir in ext_dirs {
                let Some(ext_id) = ext_dir.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let disabled = ext_dir.join(".disabled").exists();
                if let Some((version, manifest_path)) = find_latest_extension_manifest(&ext_dir)
                    && let Some(scanned) = inspect_extension_manifest(
                        profile_name,
                        ext_id,
                        &version,
                        &manifest_path,
                        !disabled,
                    )
                {
                    extensions.push(scanned);
                }
            }
        }
    }

    let mut by_profile: BTreeMap<String, Vec<&ScannedExtension>> = BTreeMap::new();
    for ext in &extensions {
        if ext.enabled && ext.passkey_capable {
            by_profile.entry(ext.profile.clone()).or_default().push(ext);
        }
    }

    let mut conflicts = Vec::new();
    for (profile, providers) in by_profile {
        if providers.len() > 1 {
            let conflicting_extensions: Vec<String> =
                providers.iter().map(|e| e.extension_id.clone()).collect();
            let conflicting_names: Vec<String> = providers.iter().map(|e| e.name.clone()).collect();
            let message = format!(
                "Profile '{profile}' has {} enabled MV3 \"world\": \"MAIN\" passkey extensions ({}); disable all but one in Archive -> Extensions or About to prevent navigator.credentials hook races.",
                providers.len(),
                conflicting_names.join(", ")
            );
            conflicts.push(PasskeyConflict {
                profile,
                conflicting_extensions,
                conflicting_names,
                message,
            });
        }
    }

    PasskeyExtensionScanReport {
        profiles_scanned,
        extensions,
        conflicts,
    }
}

fn find_latest_extension_manifest(ext_dir: &Path) -> Option<(String, PathBuf)> {
    let direct = ext_dir.join("manifest.json");
    if direct.is_file() {
        return Some(("direct".to_owned(), direct));
    }

    let mut versions: Vec<(String, PathBuf)> = fs::read_dir(ext_dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let manifest = p.join("manifest.json");
            if p.is_dir() && manifest.is_file() {
                let ver = p.file_name()?.to_str()?.to_owned();
                Some((ver, manifest))
            } else {
                None
            }
        })
        .collect();
    versions.sort_by(|a, b| a.0.cmp(&b.0));
    versions.pop()
}

/// Inspect a single unpacked MV3 `manifest.json` for `"world": "MAIN"` passkey interception.
#[must_use]
pub fn inspect_extension_manifest(
    profile: &str,
    extension_id: &str,
    version_dir: &str,
    manifest_path: &Path,
    enabled: bool,
) -> Option<ScannedExtension> {
    let raw = fs::read_to_string(manifest_path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;

    let manifest_version = val.get("manifest_version").and_then(Value::as_u64);
    let version = val
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or(version_dir)
        .to_owned();
    let raw_name = val
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(extension_id);
    let known_name = KNOWN_PASSKEY_EXTENSION_IDS
        .iter()
        .find(|(id, _)| *id == extension_id)
        .map(|(_, label)| *label);
    let name = if raw_name.starts_with("__MSG_") {
        known_name.unwrap_or(raw_name).to_owned()
    } else {
        raw_name.to_owned()
    };

    let mut has_main_world_script = false;
    let mut main_world_matches = Vec::new();
    let mut main_world_js_paths = Vec::new();

    if let Some(scripts) = val.get("content_scripts").and_then(Value::as_array) {
        for script in scripts {
            let is_main = script
                .get("world")
                .and_then(Value::as_str)
                .is_some_and(|w| w.eq_ignore_ascii_case("MAIN"));
            if !is_main {
                continue;
            }
            has_main_world_script = true;
            if let Some(matches) = script.get("matches").and_then(Value::as_array) {
                for m in matches.iter().filter_map(Value::as_str) {
                    if !main_world_matches.iter().any(|x| x == m) {
                        main_world_matches.push(m.to_owned());
                    }
                }
            }
            if let Some(js) = script.get("js").and_then(Value::as_array) {
                for j in js.iter().filter_map(Value::as_str) {
                    main_world_js_paths.push(j.to_ascii_lowercase());
                }
            }
        }
    }

    let description = val
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let name_lower = name.to_ascii_lowercase();

    let mentions_passkey_or_webauthn = main_world_js_paths.iter().any(|p| {
        p.contains("webauthn")
            || p.contains("passkey")
            || p.contains("fido")
            || p.contains("credentials")
    }) || description.contains("passkey")
        || description.contains("webauthn")
        || name_lower.contains("1password")
        || name_lower.contains("bitwarden")
        || name_lower.contains("proton pass")
        || name_lower.contains("keepassxc")
        || name_lower.contains("dashlane")
        || name_lower.contains("nordpass")
        || name_lower.contains("passkey");

    let passkey_capable =
        has_main_world_script && (known_name.is_some() || mentions_passkey_or_webauthn);

    Some(ScannedExtension {
        profile: profile.to_owned(),
        extension_id: extension_id.to_owned(),
        version,
        name,
        manifest_version,
        manifest_path: manifest_path.to_path_buf(),
        enabled,
        has_main_world_script,
        main_world_matches,
        passkey_capable,
    })
}

//! Read-only Linux `/dev/hidraw*` and BlueZ (`bluetoothd`) readiness
//! diagnostics powering inline Arch/Omarchy remediation notices in the GPUI
//! Passkey Modal footer (`BWB-1691`, `docs/auth-extensions.md` §4.2,
//! `docs/phase-3-auth-extensions.md` §4).
//!
//! Strictly read-only: NEVER invokes `sudo`, NEVER mutates `/dev` or `/etc`,
//! and NEVER alters device permissions.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// FIDO Alliance HID Usage Page (`0xF1D0`) per FIDO CTAPHID specification §3.
pub const FIDO_HID_USAGE_PAGE: u16 = 0xF1D0;

/// Injectable Linux filesystem paths inspected read-only by
/// [`check_linux_passkey_environment_at`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinuxPasskeyPaths {
    pub dev_dir: PathBuf,
    pub sys_hidraw_dir: PathBuf,
    pub sys_bluetooth_dir: PathBuf,
    pub dbus_system_socket: PathBuf,
    pub proc_dir: PathBuf,
}

impl LinuxPasskeyPaths {
    /// Standard Arch Linux / Omarchy system paths.
    #[must_use]
    pub fn system_default() -> Self {
        Self {
            dev_dir: PathBuf::from("/dev"),
            sys_hidraw_dir: PathBuf::from("/sys/class/hidraw"),
            sys_bluetooth_dir: PathBuf::from("/sys/class/bluetooth"),
            dbus_system_socket: PathBuf::from("/run/dbus/system_bus_socket"),
            proc_dir: PathBuf::from("/proc"),
        }
    }
}

impl Default for LinuxPasskeyPaths {
    fn default() -> Self {
        Self::system_default()
    }
}

/// Inspected `/dev/hidraw*` node status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HidrawNodeStatus {
    pub name: String,
    pub path: PathBuf,
    pub readable: bool,
    pub writable: bool,
    pub accessible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    pub has_fido_usage_page: bool,
    pub is_likely_fido: bool,
}

/// Inspected Bluetooth HCI controller under `/sys/class/bluetooth/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BluetoothControllerStatus {
    pub adapter_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

/// Snapshot of Linux USB HID (`hidraw`) and BlueZ (`bluetoothd`) readiness for
/// Omasium's GPUI Passkey Modal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxPasskeyEnvironment {
    pub hidraw_nodes: Vec<HidrawNodeStatus>,
    pub hidraw_total_count: usize,
    pub hidraw_accessible_count: usize,
    pub fido_hidraw_present: bool,
    pub fido_hidraw_accessible: bool,
    pub hidraw_permission_issue: bool,
    pub bluetooth_controllers: Vec<BluetoothControllerStatus>,
    pub dbus_socket_present: bool,
    pub bluetoothd_running: bool,
    pub hybrid_bluetooth_ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb_remediation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bluetooth_remediation: Option<String>,
}

impl LinuxPasskeyEnvironment {
    /// Return a calm, actionable 1-line Arch/Omarchy notice for the GPUI Passkey
    /// Modal footer if either USB permissions or Bluetooth/BlueZ require attention.
    #[must_use]
    pub fn modal_footer_notice(&self) -> Option<String> {
        if self.fido_hidraw_present && !self.fido_hidraw_accessible {
            return self.usb_remediation.clone();
        }
        if let Some(bt) = &self.bluetooth_remediation {
            return Some(bt.clone());
        }
        self.usb_remediation.clone()
    }

    /// Return all detected accessible FIDO `/dev/hidraw*` devices.
    pub fn accessible_fido_devices(&self) -> impl Iterator<Item = &HidrawNodeStatus> {
        self.hidraw_nodes
            .iter()
            .filter(|n| n.accessible && n.is_likely_fido)
    }
}

/// Inspect the live Linux host's `/dev/hidraw*` permissions and BlueZ
/// (`bluetoothd` + `/sys/class/bluetooth/`) state read-only.
#[must_use]
pub fn check_linux_passkey_environment() -> LinuxPasskeyEnvironment {
    check_linux_passkey_environment_at(&LinuxPasskeyPaths::system_default())
}

/// Inspect Linux passkey readiness against explicit injectable paths (deterministic tests).
#[must_use]
pub fn check_linux_passkey_environment_at(paths: &LinuxPasskeyPaths) -> LinuxPasskeyEnvironment {
    let hidraw_nodes = inspect_hidraw_nodes(&paths.dev_dir, &paths.sys_hidraw_dir);
    let hidraw_total_count = hidraw_nodes.len();
    let hidraw_accessible_count = hidraw_nodes.iter().filter(|n| n.accessible).count();
    let fido_hidraw_present = hidraw_nodes.iter().any(|n| n.is_likely_fido);
    let fido_hidraw_accessible = hidraw_nodes
        .iter()
        .any(|n| n.is_likely_fido && n.accessible);
    let hidraw_permission_issue = (fido_hidraw_present && !fido_hidraw_accessible)
        || (hidraw_total_count > 0 && hidraw_accessible_count == 0);

    let dbus_socket_present = paths.dbus_system_socket.exists();
    let bluetooth_controllers = inspect_bluetooth_controllers(&paths.sys_bluetooth_dir);
    let bluetoothd_running = detect_process_comm(&paths.proc_dir, "bluetoothd");
    let hybrid_bluetooth_ready =
        dbus_socket_present && bluetoothd_running && !bluetooth_controllers.is_empty();

    let usb_remediation = if fido_hidraw_present && !fido_hidraw_accessible {
        Some(
            "USB security key lacks hidraw access — install libfido2 udev rules (sudo pacman -S libfido2 && sudo udevadm control --reload-rules) and replug."
                .to_owned(),
        )
    } else if hidraw_total_count > 0 && hidraw_accessible_count == 0 {
        Some(
            "No writable /dev/hidraw* nodes — install libfido2 udev rules (sudo pacman -S libfido2) if your USB key is not detected."
                .to_owned(),
        )
    } else {
        None
    };

    let bluetooth_remediation = if !dbus_socket_present {
        Some(
            "System D-Bus socket missing — ensure dbus and bluetooth.service are active for phone QR passkeys."
                .to_owned(),
        )
    } else if bluetooth_controllers.is_empty() {
        Some(
            "No Bluetooth controller found — enable Bluetooth or run rfkill unblock bluetooth for phone QR passkeys."
                .to_owned(),
        )
    } else if !bluetoothd_running {
        Some(
            "Bluetooth service is off — run sudo systemctl enable --now bluetooth to sign in with your phone."
                .to_owned(),
        )
    } else {
        None
    };

    LinuxPasskeyEnvironment {
        hidraw_nodes,
        hidraw_total_count,
        hidraw_accessible_count,
        fido_hidraw_present,
        fido_hidraw_accessible,
        hidraw_permission_issue,
        bluetooth_controllers,
        dbus_socket_present,
        bluetoothd_running,
        hybrid_bluetooth_ready,
        usb_remediation,
        bluetooth_remediation,
    }
}

/// Walk a USB HID report descriptor and detect whether it declares the FIDO
/// Alliance Usage Page (`0xF1D0`, short item `0x06 0xD0 0xF1`).
#[must_use]
pub fn report_descriptor_has_fido_usage_page(desc: &[u8]) -> bool {
    let mut i = 0;
    while i < desc.len() {
        let header = desc[i];
        i += 1;

        // Long item (`0xFE`): next byte is data size, followed by long tag byte and data.
        if header == 0xFE {
            let Some(&data_len) = desc.get(i) else {
                break;
            };
            i = i.saturating_add(2 + usize::from(data_len));
            continue;
        }

        let size_code = header & 0x03;
        let data_len = match size_code {
            0 => 0,
            1 => 1,
            2 => 2,
            3 => 4,
            _ => unreachable!(),
        };
        let item_type = (header >> 2) & 0x03;
        let item_tag = (header >> 4) & 0x0F;

        if i + data_len > desc.len() {
            break;
        }
        let payload = &desc[i..i + data_len];
        i += data_len;

        // Global item (type == 1), Usage Page tag (tag == 0).
        if item_type == 1 && item_tag == 0 {
            let usage_page = match data_len {
                1 => u32::from(payload[0]),
                2 => u32::from(u16::from_le_bytes([payload[0], payload[1]])),
                4 => u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]),
                _ => 0,
            };
            if usage_page == u32::from(FIDO_HID_USAGE_PAGE) {
                return true;
            }
        }
    }
    false
}

fn inspect_hidraw_nodes(dev_dir: &Path, sys_hidraw_dir: &Path) -> Vec<HidrawNodeStatus> {
    let mut nodes = Vec::new();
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
            let device_name = read_hidraw_uevent_name(sys_hidraw_dir, &name);
            let has_fido_usage_page = read_hidraw_report_descriptor(sys_hidraw_dir, &name)
                .is_some_and(|bytes| report_descriptor_has_fido_usage_page(&bytes));
            let is_likely_fido = has_fido_usage_page
                || device_name
                    .as_deref()
                    .is_some_and(is_likely_fido_device_name);

            nodes.push(HidrawNodeStatus {
                name,
                path,
                readable,
                writable,
                accessible,
                device_name,
                has_fido_usage_page,
                is_likely_fido,
            });
        }
    }
    nodes.sort_by(|a, b| a.name.cmp(&b.name));
    nodes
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

fn read_hidraw_uevent_name(sys_hidraw_dir: &Path, name: &str) -> Option<String> {
    let uevent = sys_hidraw_dir.join(name).join("device").join("uevent");
    let text = fs::read_to_string(uevent).ok()?;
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

fn read_hidraw_report_descriptor(sys_hidraw_dir: &Path, name: &str) -> Option<Vec<u8>> {
    let desc_path = sys_hidraw_dir
        .join(name)
        .join("device")
        .join("report_descriptor");
    fs::read(desc_path).ok()
}

fn is_likely_fido_device_name(name: &str) -> bool {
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
        || lower.contains("feitian")
}

fn inspect_bluetooth_controllers(sys_bluetooth_dir: &Path) -> Vec<BluetoothControllerStatus> {
    let mut controllers = Vec::new();
    if let Ok(entries) = fs::read_dir(sys_bluetooth_dir) {
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            // Match `hci0`, `hci1`, ... (ignore child device entries like `hci0:256`).
            if !name.starts_with("hci") || name.contains(':') {
                continue;
            }
            let address = fs::read_to_string(entry.path().join("address"))
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            controllers.push(BluetoothControllerStatus {
                adapter_name: name,
                address,
            });
        }
    }
    controllers.sort_by(|a, b| a.adapter_name.cmp(&b.adapter_name));
    controllers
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

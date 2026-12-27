//! Pure-Rust Hyprland Unix Socket IPC Client, Monitor Hotplug Topology Tracker,
//! and Validated Omarchy / Hyprland 0.57+ Window Rule Generator (`BWB-1540`, `BWB-1678`).
//!
//! Connects to `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock`
//! (commands/queries) and `.socket2.sock` (live compositor event stream) behind a
//! mockable [`HyprlandTransport`] trait, degrading gracefully whenever Hyprland
//! is absent.

use crate::appearance::{HyprlandAppearance, RoundingProvider};
use crate::error::OmarchyError;
use omasium_config::{PeekConfig, PipConfig, PipCorner};
use omasium_core::WindowId;
use omasium_routing::ExternalLinkRequest;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Canonical Wayland `app_id` for primary tiled Omasium windows.
pub const OMASIUM_APP_ID: &str = "omasium";

/// Canonical Wayland `app_id` for keybind-only floating Little Omasium (`docs/routing-peek.md` §2.2).
pub const OMASIUM_PEEK_APP_ID: &str = "omasium-peek";

/// Canonical Wayland `app_id` for native GPUI Picture-in-Picture (`docs/downloads-media.md` §3.2).
pub const OMASIUM_PIP_APP_ID: &str = "omasium-pip";

/// Title regex matching Chromium's native Wayland WebAuthn sheet (`docs/phase-3-auth-extensions.md` §6.5).
pub const PASSKEYS_DIALOG_TITLE_REGEX: &str = "^(Passkeys & Security Keys)$";

/// Default IPC read/write timeout so a wedged socket can never block the browser UI.
const DEFAULT_IPC_TIMEOUT: Duration = Duration::from_millis(500);

/// Socket locations for a live Hyprland compositor instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HyprlandSocketPaths {
    pub command_socket: PathBuf,
    pub event_socket: PathBuf,
}

impl HyprlandSocketPaths {
    /// Discover Hyprland sockets from `$XDG_RUNTIME_DIR` and `$HYPRLAND_INSTANCE_SIGNATURE`.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())?;
        let signature = env::var("HYPRLAND_INSTANCE_SIGNATURE")
            .ok()
            .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains(".."))?;
        Some(Self::from_runtime_and_signature(&runtime_dir, &signature))
    }

    /// Construct socket paths for an explicit runtime directory and instance signature.
    #[must_use]
    pub fn from_runtime_and_signature(runtime_dir: &Path, signature: &str) -> Self {
        let base = runtime_dir.join("hypr").join(signature);
        Self {
            command_socket: base.join(".socket.sock"),
            event_socket: base.join(".socket2.sock"),
        }
    }

    /// Whether the command socket currently exists on disk.
    #[must_use]
    pub fn exists(&self) -> bool {
        self.command_socket.exists()
    }
}

/// Abstract Hyprland IPC transport enabling pure-Rust Unix sockets in production
/// and deterministic mock transports in headless unit tests.
pub trait HyprlandTransport: Send + Sync {
    /// Whether a Hyprland compositor socket appears reachable.
    fn is_available(&self) -> bool;

    /// Send a single raw Hyprland IPC command (e.g. `j/activewindow`, `dispatch focuswindow ...`)
    /// and return the raw UTF-8 reply.
    fn request(&self, command: &str) -> Result<String, OmarchyError>;

    /// Open a line-oriented iterator over raw `.socket2.sock` `EVENT>>DATA` lines.
    fn subscribe_event_lines(
        &self,
    ) -> Result<Box<dyn Iterator<Item = Result<String, OmarchyError>> + Send>, OmarchyError>;
}

/// Real Linux Unix-domain socket transport talking directly to Hyprland's `.socket.sock`
/// and `.socket2.sock`.
#[derive(Clone, Debug)]
pub struct UnixHyprlandTransport {
    paths: Option<HyprlandSocketPaths>,
    timeout: Duration,
}

impl UnixHyprlandTransport {
    /// Discover Hyprland sockets from the current process environment.
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            paths: HyprlandSocketPaths::from_env(),
            timeout: DEFAULT_IPC_TIMEOUT,
        }
    }

    /// Bind to explicit Hyprland socket paths (e.g. an isolated test Unix socket).
    #[must_use]
    pub fn with_paths(paths: HyprlandSocketPaths) -> Self {
        Self {
            paths: Some(paths),
            timeout: DEFAULT_IPC_TIMEOUT,
        }
    }

    /// Override the socket read/write timeout.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Return discovered socket paths, if present.
    #[must_use]
    pub fn paths(&self) -> Option<&HyprlandSocketPaths> {
        self.paths.as_ref()
    }
}

impl HyprlandTransport for UnixHyprlandTransport {
    fn is_available(&self) -> bool {
        self.paths.as_ref().is_some_and(HyprlandSocketPaths::exists)
    }

    fn request(&self, command: &str) -> Result<String, OmarchyError> {
        let paths = self.paths.as_ref().ok_or_else(|| {
            OmarchyError::HyprlandUnavailable(
                "HYPRLAND_INSTANCE_SIGNATURE or XDG_RUNTIME_DIR is unset".to_owned(),
            )
        })?;
        if !paths.command_socket.exists() {
            return Err(OmarchyError::HyprlandUnavailable(format!(
                "socket `{}` does not exist",
                paths.command_socket.display()
            )));
        }
        let mut stream =
            UnixStream::connect(&paths.command_socket).map_err(OmarchyError::HyprlandSocket)?;
        let _ = stream.set_read_timeout(Some(self.timeout));
        let _ = stream.set_write_timeout(Some(self.timeout));
        stream
            .write_all(command.as_bytes())
            .map_err(OmarchyError::HyprlandSocket)?;
        let mut reply = String::new();
        stream
            .read_to_string(&mut reply)
            .map_err(OmarchyError::HyprlandSocket)?;
        Ok(reply)
    }

    fn subscribe_event_lines(
        &self,
    ) -> Result<Box<dyn Iterator<Item = Result<String, OmarchyError>> + Send>, OmarchyError> {
        let paths = self.paths.as_ref().ok_or_else(|| {
            OmarchyError::HyprlandUnavailable(
                "HYPRLAND_INSTANCE_SIGNATURE or XDG_RUNTIME_DIR is unset".to_owned(),
            )
        })?;
        if !paths.event_socket.exists() {
            return Err(OmarchyError::HyprlandUnavailable(format!(
                "event socket `{}` does not exist",
                paths.event_socket.display()
            )));
        }
        let stream =
            UnixStream::connect(&paths.event_socket).map_err(OmarchyError::HyprlandSocket)?;
        let reader = BufReader::new(stream);
        let iter = reader.lines().map(|line| {
            line.map_err(OmarchyError::HyprlandSocket)
                .map(|l| l.trim_end_matches('\r').to_owned())
        });
        Ok(Box::new(iter))
    }
}

/// Deterministic mock transport for unit and integration testing without a live compositor.
#[derive(Debug, Default)]
pub struct MockHyprlandTransport {
    available: Mutex<bool>,
    responses: Mutex<BTreeMap<String, VecDeque<String>>>,
    default_dispatch_reply: Mutex<String>,
    recorded_commands: Mutex<Vec<String>>,
    event_lines: Mutex<Vec<String>>,
}

impl MockHyprlandTransport {
    /// Create an available mock transport with `"ok"` default dispatch replies.
    #[must_use]
    pub fn new() -> Self {
        Self {
            available: Mutex::new(true),
            responses: Mutex::new(BTreeMap::new()),
            default_dispatch_reply: Mutex::new("ok".to_owned()),
            recorded_commands: Mutex::new(Vec::new()),
            event_lines: Mutex::new(Vec::new()),
        }
    }

    /// Create a mock transport simulating an absent Hyprland environment.
    #[must_use]
    pub fn unavailable() -> Self {
        let mock = Self::new();
        *mock.available.lock() = false;
        mock
    }

    /// Toggle simulated compositor availability.
    pub fn set_available(&self, available: bool) {
        *self.available.lock() = available;
    }

    /// Queue a canned response for a specific IPC command (e.g. `"j/activewindow"`).
    ///
    /// If only one response is queued for a command, it is reused on subsequent calls;
    /// if multiple responses are queued, they are consumed in FIFO order until the last remains.
    pub fn push_response(&self, command: impl Into<String>, response: impl Into<String>) {
        self.responses
            .lock()
            .entry(command.into())
            .or_default()
            .push_back(response.into());
    }

    /// Replace all queued responses for `command` with a single response.
    pub fn set_response(&self, command: impl Into<String>, response: impl Into<String>) {
        let mut queue = VecDeque::new();
        queue.push_back(response.into());
        self.responses.lock().insert(command.into(), queue);
    }

    /// Append raw `.socket2.sock` event lines to yield from `subscribe_event_lines`.
    pub fn push_event_line(&self, line: impl Into<String>) {
        self.event_lines.lock().push(line.into());
    }

    /// Return all IPC commands recorded by this mock transport.
    #[must_use]
    pub fn recorded_commands(&self) -> Vec<String> {
        self.recorded_commands.lock().clone()
    }
}

impl HyprlandTransport for MockHyprlandTransport {
    fn is_available(&self) -> bool {
        *self.available.lock()
    }

    fn request(&self, command: &str) -> Result<String, OmarchyError> {
        if !*self.available.lock() {
            return Err(OmarchyError::HyprlandUnavailable(
                "mock Hyprland compositor unavailable".to_owned(),
            ));
        }
        self.recorded_commands.lock().push(command.to_owned());
        let mut responses = self.responses.lock();
        if let Some(queue) = responses.get_mut(command) {
            if queue.len() > 1 {
                if let Some(reply) = queue.pop_front() {
                    return Ok(reply);
                }
            } else if let Some(reply) = queue.front() {
                return Ok(reply.clone());
            }
        }
        if command.starts_with("dispatch ") {
            return Ok(self.default_dispatch_reply.lock().clone());
        }
        Err(OmarchyError::HyprlandProtocol(format!(
            "no mock response registered for command `{command}`"
        )))
    }

    fn subscribe_event_lines(
        &self,
    ) -> Result<Box<dyn Iterator<Item = Result<String, OmarchyError>> + Send>, OmarchyError> {
        if !*self.available.lock() {
            return Err(OmarchyError::HyprlandUnavailable(
                "mock Hyprland compositor unavailable".to_owned(),
            ));
        }
        let lines = self.event_lines.lock().clone();
        Ok(Box::new(lines.into_iter().map(Ok)))
    }
}

/// Compact workspace reference embedded in Hyprland client/monitor JSON objects.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HyprlandWorkspaceRef {
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub name: String,
}

/// Focused window reported by `j/activewindow`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HyprlandActiveWindow {
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub initial_class: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub initial_title: String,
    #[serde(default)]
    pub pid: i64,
    #[serde(default)]
    pub workspace: HyprlandWorkspaceRef,
    #[serde(default)]
    pub monitor: i32,
    #[serde(default)]
    pub floating: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub at: [i32; 2],
    #[serde(default)]
    pub size: [i32; 2],
}

impl HyprlandActiveWindow {
    /// Non-empty normalized window class (`class`, falling back to `initial_class`).
    #[must_use]
    pub fn effective_class(&self) -> Option<&str> {
        let primary = self.class.trim();
        if !primary.is_empty() {
            return Some(primary);
        }
        let initial = self.initial_class.trim();
        if !initial.is_empty() {
            Some(initial)
        } else {
            None
        }
    }
}

/// Window entry reported by `j/clients`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HyprlandClientEntry {
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub mapped: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub at: [i32; 2],
    #[serde(default)]
    pub size: [i32; 2],
    #[serde(default)]
    pub workspace: HyprlandWorkspaceRef,
    #[serde(default)]
    pub floating: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub monitor: i32,
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub initial_class: String,
    #[serde(default)]
    pub initial_title: String,
    #[serde(default)]
    pub pid: i64,
    #[serde(default)]
    pub focus_history_id: i32,
}

impl HyprlandClientEntry {
    /// Whether this client is one of Omasium's Wayland windows (`omasium`, `omasium-peek`, `omasium-pip`).
    #[must_use]
    pub fn is_omasium(&self) -> bool {
        let cls = self.class.trim();
        let init = self.initial_class.trim();
        matches!(
            cls,
            OMASIUM_APP_ID | OMASIUM_PEEK_APP_ID | OMASIUM_PIP_APP_ID
        ) || matches!(
            init,
            OMASIUM_APP_ID | OMASIUM_PEEK_APP_ID | OMASIUM_PIP_APP_ID
        )
    }
}

/// Output monitor reported by `j/monitors`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HyprlandMonitor {
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub make: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub serial: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub refresh_rate: f64,
    #[serde(default)]
    pub x: i32,
    #[serde(default)]
    pub y: i32,
    #[serde(default)]
    pub active_workspace: HyprlandWorkspaceRef,
    #[serde(default = "default_scale")]
    pub scale: f64,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub disabled: bool,
}

const fn default_scale() -> f64 {
    1.0
}

impl HyprlandMonitor {
    /// Stable display identity surviving connector renumbering across dock/undock cycles.
    #[must_use]
    pub fn stable_identity(&self) -> String {
        if !self.serial.trim().is_empty() {
            format!(
                "{}:{}:{}",
                self.make.trim(),
                self.model.trim(),
                self.serial.trim()
            )
        } else if !self.description.trim().is_empty() {
            self.description.trim().to_owned()
        } else {
            self.name.trim().to_owned()
        }
    }
}

/// Workspace entry reported by `j/workspaces`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HyprlandWorkspace {
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub monitor: String,
    #[serde(default)]
    pub monitor_id: i32,
    #[serde(default)]
    pub windows: u32,
    #[serde(default)]
    pub hasfullscreen: bool,
    #[serde(default)]
    pub lastwindow: String,
    #[serde(default)]
    pub lastwindowtitle: String,
}

/// Raw JSON shape returned by `j/getoption <option>`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
struct HyprlandOptionReply {
    #[serde(default)]
    int: Option<i64>,
    #[serde(default, rename = "bool")]
    bool_val: Option<bool>,
    #[serde(default)]
    set: bool,
}

/// Selector used to locate and focus an existing Omasium window (e.g. cross-window `Ctrl+K`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowFocusTarget {
    /// Focus an exact Hyprland client address (`0x...`).
    Address(String),
    /// Focus an Omasium client matching PID and optional title substring.
    PidAndTitle {
        pid: i64,
        title_contains: Option<String>,
    },
    /// Focus an existing Omasium window (`app_id`) currently on a specific Hyprland workspace.
    AppIdOnWorkspace {
        app_id: String,
        workspace_id: Option<i32>,
    },
}

/// Result of attempting to focus an existing Omasium window via Hyprland IPC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FocusOutcome {
    Focused {
        address: String,
        workspace_id: i32,
        monitor_id: i32,
    },
    NotFound,
    CompositorUnavailable,
}

/// Parsed event emitted by Hyprland's `.socket2.sock` stream (`EVENT>>DATA`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HyprlandEvent {
    Workspace {
        name: String,
    },
    WorkspaceV2 {
        id: i32,
        name: String,
    },
    FocusedMonitor {
        monitor: String,
        workspace: String,
    },
    ActiveWindow {
        class: String,
        title: String,
    },
    ActiveWindowV2 {
        address: String,
    },
    MonitorAdded {
        name: String,
    },
    MonitorAddedV2 {
        id: i32,
        name: String,
        description: String,
    },
    MonitorRemoved {
        name: String,
    },
    MonitorRemovedV2 {
        id: i32,
        name: String,
        description: String,
    },
    OpenWindow {
        address: String,
        workspace: String,
        class: String,
        title: String,
    },
    CloseWindow {
        address: String,
    },
    MoveWindow {
        address: String,
        workspace: String,
    },
    MoveWindowV2 {
        address: String,
        workspace_id: i32,
        workspace_name: String,
    },
    ConfigReloaded,
    Unknown {
        event: String,
        data: String,
    },
}

/// Parse one raw `EVENT>>DATA` line from Hyprland `.socket2.sock`.
#[must_use]
pub fn parse_hyprland_event_line(line: &str) -> Option<HyprlandEvent> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let (event, data) = trimmed.split_once(">>")?;
    let parsed = match event {
        "workspace" => HyprlandEvent::Workspace {
            name: data.to_owned(),
        },
        "workspacev2" => {
            let (id_str, name) = data.split_once(',')?;
            let id = id_str.parse::<i32>().ok()?;
            HyprlandEvent::WorkspaceV2 {
                id,
                name: name.to_owned(),
            }
        }
        "focusedmon" => {
            let (monitor, workspace) = data.split_once(',')?;
            HyprlandEvent::FocusedMonitor {
                monitor: monitor.to_owned(),
                workspace: workspace.to_owned(),
            }
        }
        "activewindow" => {
            let (class, title) = data.split_once(',')?;
            HyprlandEvent::ActiveWindow {
                class: class.to_owned(),
                title: title.to_owned(),
            }
        }
        "activewindowv2" => HyprlandEvent::ActiveWindowV2 {
            address: normalize_address(data),
        },
        "monitoradded" => HyprlandEvent::MonitorAdded {
            name: data.to_owned(),
        },
        "monitoraddedv2" => {
            let mut parts = data.splitn(3, ',');
            let id = parts.next()?.parse::<i32>().ok()?;
            let name = parts.next()?.to_owned();
            let description = parts.next().unwrap_or_default().to_owned();
            HyprlandEvent::MonitorAddedV2 {
                id,
                name,
                description,
            }
        }
        "monitorremoved" => HyprlandEvent::MonitorRemoved {
            name: data.to_owned(),
        },
        "monitorremovedv2" => {
            let mut parts = data.splitn(3, ',');
            let id = parts.next()?.parse::<i32>().ok()?;
            let name = parts.next()?.to_owned();
            let description = parts.next().unwrap_or_default().to_owned();
            HyprlandEvent::MonitorRemovedV2 {
                id,
                name,
                description,
            }
        }
        "openwindow" => {
            let mut parts = data.splitn(4, ',');
            let address = normalize_address(parts.next()?);
            let workspace = parts.next()?.to_owned();
            let class = parts.next()?.to_owned();
            let title = parts.next().unwrap_or_default().to_owned();
            HyprlandEvent::OpenWindow {
                address,
                workspace,
                class,
                title,
            }
        }
        "closewindow" => HyprlandEvent::CloseWindow {
            address: normalize_address(data),
        },
        "movewindow" => {
            let (address, workspace) = data.split_once(',')?;
            HyprlandEvent::MoveWindow {
                address: normalize_address(address),
                workspace: workspace.to_owned(),
            }
        }
        "movewindowv2" => {
            let mut parts = data.splitn(3, ',');
            let address = normalize_address(parts.next()?);
            let workspace_id = parts.next()?.parse::<i32>().ok()?;
            let workspace_name = parts.next().unwrap_or_default().to_owned();
            HyprlandEvent::MoveWindowV2 {
                address,
                workspace_id,
                workspace_name,
            }
        }
        "configreloaded" => HyprlandEvent::ConfigReloaded,
        other => HyprlandEvent::Unknown {
            event: other.to_owned(),
            data: data.to_owned(),
        },
    };
    Some(parsed)
}

/// High-level typed Hyprland IPC client parameterized over [`HyprlandTransport`].
pub struct HyprlandClient<T: HyprlandTransport = UnixHyprlandTransport> {
    transport: T,
}

impl HyprlandClient<UnixHyprlandTransport> {
    /// Discover Hyprland IPC sockets from environment variables.
    /// Never fails when Hyprland is absent; check [`Self::is_available`].
    #[must_use]
    pub fn discover() -> Self {
        Self {
            transport: UnixHyprlandTransport::from_env(),
        }
    }
}

impl<T: HyprlandTransport> HyprlandClient<T> {
    /// Construct a client backed by any [`HyprlandTransport`].
    #[must_use]
    pub const fn new(transport: T) -> Self {
        Self { transport }
    }

    /// Borrow the underlying transport.
    #[must_use]
    pub const fn transport(&self) -> &T {
        &self.transport
    }

    /// Whether the Hyprland compositor socket is currently reachable.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.transport.is_available()
    }

    /// Query the currently focused Hyprland window (`j/activewindow`).
    ///
    /// Returns `Ok(None)` when no window is focused (Hyprland replies `{}`).
    pub fn active_window(&self) -> Result<Option<HyprlandActiveWindow>, OmarchyError> {
        let raw = self.transport.request("j/activewindow")?;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "{}" || trimmed == "null" {
            return Ok(None);
        }
        let win: HyprlandActiveWindow = serde_json::from_str(trimmed).map_err(|e| {
            OmarchyError::HyprlandProtocol(format!("invalid j/activewindow JSON: {e}"))
        })?;
        if win.address.is_empty() && win.effective_class().is_none() {
            Ok(None)
        } else {
            Ok(Some(win))
        }
    }

    /// Best-effort lookup of the focused caller window class for `omasium-routing`'s
    /// `source_app` matcher (`docs/routing-peek.md` §4).
    ///
    /// Gracefully returns `None` when Hyprland is unavailable or no window is focused.
    #[must_use]
    pub fn active_window_class(&self) -> Option<String> {
        self.active_window()
            .ok()
            .flatten()
            .and_then(|win| win.effective_class().map(str::to_owned))
    }

    /// Populate [`ExternalLinkRequest::source_app`] from the currently focused Hyprland
    /// window class if the caller did not already specify one.
    #[must_use]
    pub fn enrich_external_link_request(
        &self,
        mut req: ExternalLinkRequest,
    ) -> ExternalLinkRequest {
        if req.source_app.is_none() {
            req.source_app = self.active_window_class();
        }
        req
    }

    /// List all connected Hyprland monitors (`j/monitors`).
    pub fn monitors(&self) -> Result<Vec<HyprlandMonitor>, OmarchyError> {
        let raw = self.transport.request("j/monitors")?;
        serde_json::from_str(&raw)
            .map_err(|e| OmarchyError::HyprlandProtocol(format!("invalid j/monitors JSON: {e}")))
    }

    /// List all active Hyprland workspaces (`j/workspaces`).
    pub fn workspaces(&self) -> Result<Vec<HyprlandWorkspace>, OmarchyError> {
        let raw = self.transport.request("j/workspaces")?;
        serde_json::from_str(&raw)
            .map_err(|e| OmarchyError::HyprlandProtocol(format!("invalid j/workspaces JSON: {e}")))
    }

    /// List all mapped/unmapped Hyprland client windows (`j/clients`).
    pub fn clients(&self) -> Result<Vec<HyprlandClientEntry>, OmarchyError> {
        let raw = self.transport.request("j/clients")?;
        serde_json::from_str(&raw)
            .map_err(|e| OmarchyError::HyprlandProtocol(format!("invalid j/clients JSON: {e}")))
    }

    /// List only Omasium windows (`omasium`, `omasium-peek`, `omasium-pip`).
    pub fn omasium_clients(&self) -> Result<Vec<HyprlandClientEntry>, OmarchyError> {
        Ok(self
            .clients()?
            .into_iter()
            .filter(HyprlandClientEntry::is_omasium)
            .collect())
    }

    /// Query `decoration:rounding` from Hyprland (`j/getoption decoration:rounding`).
    pub fn decoration_rounding(&self) -> Result<u32, OmarchyError> {
        let raw = self.transport.request("j/getoption decoration:rounding")?;
        let opt: HyprlandOptionReply = serde_json::from_str(&raw).map_err(|e| {
            OmarchyError::HyprlandProtocol(format!("invalid decoration:rounding JSON: {e}"))
        })?;
        let _ = opt.set;
        Ok(opt.int.unwrap_or(0).clamp(0, 64) as u32)
    }

    /// Query `general:border_size` from Hyprland (`j/getoption general:border_size`).
    pub fn border_size(&self) -> Result<u32, OmarchyError> {
        let raw = self.transport.request("j/getoption general:border_size")?;
        let opt: HyprlandOptionReply = serde_json::from_str(&raw).map_err(|e| {
            OmarchyError::HyprlandProtocol(format!("invalid general:border_size JSON: {e}"))
        })?;
        Ok(opt.int.unwrap_or(0).clamp(0, 32) as u32)
    }

    /// Query `cursor:no_warps` from Hyprland (`j/getoption cursor:no_warps`).
    pub fn cursor_no_warps(&self) -> Result<bool, OmarchyError> {
        let raw = self.transport.request("j/getoption cursor:no_warps")?;
        let opt: HyprlandOptionReply = serde_json::from_str(&raw).map_err(|e| {
            OmarchyError::HyprlandProtocol(format!("invalid cursor:no_warps JSON: {e}"))
        })?;
        Ok(opt.bool_val.unwrap_or_else(|| opt.int.unwrap_or(0) != 0))
    }

    /// Focus an exact Hyprland window address via `dispatch focuswindow address:<addr>`.
    pub fn focus_window_by_address(&self, address: &str) -> Result<(), OmarchyError> {
        let addr = validate_hyprland_address(address)?;
        let reply = self
            .transport
            .request(&format!("dispatch focuswindow address:{addr}"))?;
        check_dispatch_ok(&reply)
    }

    /// Focus an exact Hyprland window address without warping the user's physical OS mouse
    /// cursor. Temporarily enables `cursor:no_warps` around `dispatch focuswindow` inside a
    /// single atomic Hyprland `[[BATCH]]` IPC request whenever `cursor:no_warps` is disabled.
    pub fn focus_window_by_address_no_warp(&self, address: &str) -> Result<(), OmarchyError> {
        let addr = validate_hyprland_address(address)?;
        if self.cursor_no_warps().unwrap_or(false) {
            return self.focus_window_by_address(&addr);
        }
        let reply = self.transport.request(&format!(
            "[[BATCH]]keyword cursor:no_warps 1;dispatch focuswindow address:{addr};keyword cursor:no_warps 0"
        ))?;
        check_batch_dispatch_ok(&reply)
    }

    /// Focus a Hyprland workspace by numeric ID (`dispatch workspace <id>`).
    pub fn focus_workspace(&self, workspace_id: i32) -> Result<(), OmarchyError> {
        if workspace_id <= 0 {
            return Err(OmarchyError::HyprlandCommandFailed(format!(
                "workspace ID must be positive, got {workspace_id}"
            )));
        }
        let reply = self
            .transport
            .request(&format!("dispatch workspace {workspace_id}"))?;
        check_dispatch_ok(&reply)
    }

    /// Focus an existing Omasium window (for cross-window `Ctrl+K`, launcher selection,
    /// or `xdg-open` tab reuse) without spawning duplicates or mutating profiles.
    pub fn focus_omasium_window(
        &self,
        target: &WindowFocusTarget,
    ) -> Result<FocusOutcome, OmarchyError> {
        self.focus_omasium_window_inner(target, false)
    }

    /// Focus an existing Omasium window without warping the user's physical mouse cursor.
    pub fn focus_omasium_window_no_warp(
        &self,
        target: &WindowFocusTarget,
    ) -> Result<FocusOutcome, OmarchyError> {
        self.focus_omasium_window_inner(target, true)
    }

    fn focus_omasium_window_inner(
        &self,
        target: &WindowFocusTarget,
        no_warp: bool,
    ) -> Result<FocusOutcome, OmarchyError> {
        if !self.is_available() {
            return Ok(FocusOutcome::CompositorUnavailable);
        }
        let clients = self.omasium_clients()?;
        let matched = match target {
            WindowFocusTarget::Address(addr) => {
                let norm = normalize_address(addr);
                clients
                    .into_iter()
                    .find(|c| normalize_address(&c.address) == norm)
            }
            WindowFocusTarget::PidAndTitle {
                pid,
                title_contains,
            } => clients.into_iter().find(|c| {
                c.pid == *pid
                    && title_contains
                        .as_deref()
                        .is_none_or(|needle| c.title.contains(needle))
            }),
            WindowFocusTarget::AppIdOnWorkspace {
                app_id,
                workspace_id,
            } => clients
                .into_iter()
                .filter(|c| {
                    (c.class == *app_id || c.initial_class == *app_id)
                        && workspace_id.is_none_or(|ws| c.workspace.id == ws)
                })
                .min_by_key(|c| c.focus_history_id),
        };

        let Some(client) = matched else {
            return Ok(FocusOutcome::NotFound);
        };
        if no_warp {
            self.focus_window_by_address_no_warp(&client.address)?;
        } else {
            self.focus_window_by_address(&client.address)?;
        }
        Ok(FocusOutcome::Focused {
            address: normalize_address(&client.address),
            workspace_id: client.workspace.id,
            monitor_id: client.monitor,
        })
    }

    /// Subscribe to parsed [`HyprlandEvent`]s from `.socket2.sock`.
    pub fn subscribe_events(
        &self,
    ) -> Result<Box<dyn Iterator<Item = Result<HyprlandEvent, OmarchyError>> + Send>, OmarchyError>
    {
        let raw_lines = self.transport.subscribe_event_lines()?;
        let iter = raw_lines.filter_map(|item| match item {
            Ok(line) => parse_hyprland_event_line(&line).map(Ok),
            Err(err) => Some(Err(err)),
        });
        Ok(Box::new(iter))
    }
}

impl<T: HyprlandTransport> RoundingProvider for HyprlandClient<T> {
    fn query_appearance(&self) -> Option<HyprlandAppearance> {
        if !self.is_available() {
            return None;
        }
        let rounding = self.decoration_rounding().ok()?;
        let border_size = self.border_size().unwrap_or(0);
        Some(HyprlandAppearance {
            rounding,
            border_size,
        })
    }
}

/// Window-to-profile & display placement record tracked across monitor hotplug events.
///
/// Invariant (`docs/decisions.md`, `docs/implementation.md` Phase 6):
/// Unplugging a monitor, reconnecting a dock, or switching Hyprland workspaces NEVER
/// mutates `actual_profile` and NEVER spawns a duplicate window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedWindowBinding {
    pub window_id: WindowId,
    pub hyprland_address: String,
    /// Immutable actual profile bound to this window (e.g. `"Main"`, `"Studio"`, `"Private"`).
    pub actual_profile: String,
    pub workspace_name: Option<String>,
    pub preferred_display: Option<String>,
    pub local_slot: Option<u32>,
    pub current_hyprland_workspace: Option<String>,
    /// Set when the window's preferred display is unplugged; cleared automatically on reconnect.
    pub preferred_display_detached: bool,
}

/// Effect emitted by [`DesktopTopologyTracker::apply_event`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TopologyEffect {
    /// Monitor connected; any previously detached bindings for this display are reattached.
    MonitorConnected {
        name: String,
        identity: String,
        reattached_windows: Vec<WindowId>,
    },
    /// Monitor disconnected; affected windows preserve their exact profile & workspace link.
    MonitorDisconnected {
        name: String,
        affected_windows: Vec<WindowId>,
    },
    /// Hyprland switched workspace or focused monitor; never spawns or duplicates a window.
    WorkspaceChanged {
        workspace_name: String,
        should_spawn_window: bool,
    },
    /// Existing Omasium window moved between Hyprland workspaces without changing profile.
    WindowMoved {
        window_id: WindowId,
        workspace_name: String,
        preserved_profile: String,
    },
    /// Hyprland configuration reloaded; theme rounding should be re-queried.
    ReloadAppearance,
    /// Event required no browser state change.
    Noop,
}

/// Tracks connected displays and Omasium window bindings across Hyprland hotplug &
/// workspace events without ever silently switching profiles or spawning windows.
#[derive(Clone, Debug, Default)]
pub struct DesktopTopologyTracker {
    monitors_by_name: BTreeMap<String, String>,
    windows: BTreeMap<WindowId, TrackedWindowBinding>,
}

impl DesktopTopologyTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Seed initial monitor inventory from `HyprlandClient::monitors()`.
    pub fn sync_monitors(&mut self, monitors: &[HyprlandMonitor]) {
        self.monitors_by_name.clear();
        for mon in monitors {
            if !mon.disabled {
                self.monitors_by_name
                    .insert(mon.name.clone(), mon.stable_identity());
            }
        }
        self.reconcile_detached_flags();
    }

    /// Register an open Omasium window with its immutable `actual_profile`.
    pub fn register_window(&mut self, mut binding: TrackedWindowBinding) {
        binding.hyprland_address = normalize_address(&binding.hyprland_address);
        binding.preferred_display_detached = binding
            .preferred_display
            .as_deref()
            .is_some_and(|disp| !self.is_display_connected(disp));
        self.windows.insert(binding.window_id, binding);
    }

    /// Remove a closed Omasium window from tracking.
    pub fn unregister_window(&mut self, window_id: WindowId) -> Option<TrackedWindowBinding> {
        self.windows.remove(&window_id)
    }

    /// Inspect a tracked window binding.
    #[must_use]
    pub fn window(&self, window_id: WindowId) -> Option<&TrackedWindowBinding> {
        self.windows.get(&window_id)
    }

    /// List all currently connected monitor names and stable identities.
    #[must_use]
    pub fn connected_monitors(&self) -> &BTreeMap<String, String> {
        &self.monitors_by_name
    }

    /// Whether a display matching either connector name or stable identity is connected.
    #[must_use]
    pub fn is_display_connected(&self, display: &str) -> bool {
        self.monitors_by_name
            .iter()
            .any(|(name, ident)| name == display || ident == display)
    }

    /// Resolve an existing window mapped to `workspace_name` at focus time.
    #[must_use]
    pub fn find_window_for_workspace(&self, workspace_name: &str) -> Option<&TrackedWindowBinding> {
        self.windows
            .values()
            .find(|w| w.workspace_name.as_deref() == Some(workspace_name))
    }

    /// Consume a live [`HyprlandEvent`] while guaranteeing profile immutability and
    /// zero unsolicited window creation.
    pub fn apply_event(&mut self, event: &HyprlandEvent) -> TopologyEffect {
        match event {
            HyprlandEvent::MonitorAdded { name } => {
                self.monitors_by_name.insert(name.clone(), name.clone());
                let reattached = self.reconcile_detached_flags();
                TopologyEffect::MonitorConnected {
                    name: name.clone(),
                    identity: name.clone(),
                    reattached_windows: reattached,
                }
            }
            HyprlandEvent::MonitorAddedV2 {
                name, description, ..
            } => {
                let identity = if description.trim().is_empty() {
                    name.clone()
                } else {
                    description.trim().to_owned()
                };
                self.monitors_by_name.insert(name.clone(), identity.clone());
                let reattached = self.reconcile_detached_flags();
                TopologyEffect::MonitorConnected {
                    name: name.clone(),
                    identity,
                    reattached_windows: reattached,
                }
            }
            HyprlandEvent::MonitorRemoved { name }
            | HyprlandEvent::MonitorRemovedV2 { name, .. } => {
                let removed_identity = self.monitors_by_name.remove(name);
                let mut affected = Vec::new();
                for binding in self.windows.values_mut() {
                    let matches_removed = binding
                        .preferred_display
                        .as_deref()
                        .is_some_and(|d| d == name || removed_identity.as_deref() == Some(d));
                    if matches_removed {
                        binding.preferred_display_detached = true;
                        // Actual profile and workspace link remain strictly untouched!
                        affected.push(binding.window_id);
                    }
                }
                TopologyEffect::MonitorDisconnected {
                    name: name.clone(),
                    affected_windows: affected,
                }
            }
            HyprlandEvent::Workspace { name }
            | HyprlandEvent::WorkspaceV2 { name, .. }
            | HyprlandEvent::FocusedMonitor {
                workspace: name, ..
            } => TopologyEffect::WorkspaceChanged {
                workspace_name: name.clone(),
                should_spawn_window: false,
            },
            HyprlandEvent::MoveWindow { address, workspace } => {
                self.apply_window_move(address, workspace)
            }
            HyprlandEvent::MoveWindowV2 {
                address,
                workspace_name,
                ..
            } => self.apply_window_move(address, workspace_name),
            HyprlandEvent::CloseWindow { address } => {
                let norm = normalize_address(address);
                if let Some((&wid, _)) = self
                    .windows
                    .iter()
                    .find(|(_, b)| normalize_address(&b.hyprland_address) == norm)
                {
                    self.windows.remove(&wid);
                }
                TopologyEffect::Noop
            }
            HyprlandEvent::ConfigReloaded => TopologyEffect::ReloadAppearance,
            HyprlandEvent::ActiveWindow { .. }
            | HyprlandEvent::ActiveWindowV2 { .. }
            | HyprlandEvent::OpenWindow { .. }
            | HyprlandEvent::Unknown { .. } => TopologyEffect::Noop,
        }
    }

    fn apply_window_move(&mut self, address: &str, workspace_name: &str) -> TopologyEffect {
        let norm = normalize_address(address);
        for binding in self.windows.values_mut() {
            if normalize_address(&binding.hyprland_address) == norm {
                binding.current_hyprland_workspace = Some(workspace_name.to_owned());
                return TopologyEffect::WindowMoved {
                    window_id: binding.window_id,
                    workspace_name: workspace_name.to_owned(),
                    preserved_profile: binding.actual_profile.clone(),
                };
            }
        }
        TopologyEffect::Noop
    }

    fn reconcile_detached_flags(&mut self) -> Vec<WindowId> {
        let connected: Vec<(String, String)> = self
            .monitors_by_name
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut reattached = Vec::new();
        for binding in self.windows.values_mut() {
            if let Some(pref) = binding.preferred_display.as_deref() {
                let is_present = connected.iter().any(|(n, id)| n == pref || id == pref);
                if is_present && binding.preferred_display_detached {
                    binding.preferred_display_detached = false;
                    reattached.push(binding.window_id);
                } else if !is_present {
                    binding.preferred_display_detached = true;
                }
            }
        }
        reattached
    }
}

/// Validated Hyprland window rule set for Omasium's floating surfaces (`BWB-1540`, `BWB-1678`):
/// - Little Omasium (`app_id = omasium-peek`, centered `960×680` float)
/// - Native GPUI Picture-in-Picture (`app_id = omasium-pip`, pinned `600×338` aspect-locked, `+pip`)
/// - Chromium native WebAuthn dialog (`title:^(Passkeys & Security Keys)$`, centered float)
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmasiumHyprlandRules {
    pub peek_app_id: String,
    pub peek_size: [u32; 2],
    pub pip_app_id: String,
    pub pip_size: [u32; 2],
    pub pip_corner: PipCorner,
    pub pip_pin_across_workspaces: bool,
    pub passkeys_title_regex: String,
}

impl Default for OmasiumHyprlandRules {
    fn default() -> Self {
        Self::from_configs(&PeekConfig::default(), &PipConfig::default())
    }
}

impl OmasiumHyprlandRules {
    /// Construct validated rules directly from `omasium-config`'s `PeekConfig` and `PipConfig`.
    #[must_use]
    pub fn from_configs(peek: &PeekConfig, pip: &PipConfig) -> Self {
        Self {
            peek_app_id: OMASIUM_PEEK_APP_ID.to_owned(),
            peek_size: peek.size,
            pip_app_id: OMASIUM_PIP_APP_ID.to_owned(),
            pip_size: pip.size,
            pip_corner: pip.corner,
            pip_pin_across_workspaces: pip.pin_across_workspaces,
            passkeys_title_regex: PASSKEYS_DIALOG_TITLE_REGEX.to_owned(),
        }
    }

    /// Validate all matchers, sizes, and control-character safety before rendering rules.
    pub fn validate(&self) -> Result<(), OmarchyError> {
        validate_matcher_token("peek_app_id", &self.peek_app_id)?;
        validate_matcher_token("pip_app_id", &self.pip_app_id)?;
        validate_matcher_token("passkeys_title_regex", &self.passkeys_title_regex)?;
        if self.peek_size[0] < 320 || self.peek_size[1] < 240 {
            return Err(OmarchyError::InvalidWindowRule(format!(
                "peek_size {:?} must be at least 320x240",
                self.peek_size
            )));
        }
        if self.pip_size[0] < 240 || self.pip_size[1] < 135 {
            return Err(OmarchyError::InvalidWindowRule(format!(
                "pip_size {:?} must be at least 240x135",
                self.pip_size
            )));
        }
        Ok(())
    }

    /// Return the `(x_expr, y_expr)` Hyprland move expression for `self.pip_corner`.
    #[must_use]
    pub const fn pip_move_expr(&self) -> (&'static str, &'static str) {
        match self.pip_corner {
            PipCorner::TopRight => ("(monitor_w-window_w-40)", "(monitor_h*0.04)"),
            PipCorner::BottomRight => ("(monitor_w-window_w-40)", "(monitor_h-window_h-40)"),
            PipCorner::TopLeft => ("40", "(monitor_h*0.04)"),
            PipCorner::BottomLeft => ("40", "(monitor_h-window_h-40)"),
        }
    }

    /// Render validated Omarchy 4.6+ Hyprland Lua window rules (`o.window(...)`),
    /// matching `/usr/share/omarchy/default/hypr/apps/pip.lua` and `system.lua`.
    pub fn render_omarchy_lua(&self) -> Result<String, OmarchyError> {
        self.validate()?;
        let (mx, my) = self.pip_move_expr();
        let peek_cls = format!("^{}$", lua_escape(&self.peek_app_id));
        let pip_cls = format!("^{}$", lua_escape(&self.pip_app_id));
        let passkeys_title = lua_escape(&self.passkeys_title_regex);
        let pin_bool = if self.pip_pin_across_workspaces {
            "true"
        } else {
            "false"
        };

        Ok(format!(
            "-- Omasium Hyprland window rules (generated by omasium-omarchy)\n\
             \n\
             -- Little Omasium: keybind-only floating quick-lookup window.\n\
             o.window({{ class = \"{peek_cls}\" }}, {{\n\
             \x20\x20float = true,\n\
             \x20\x20center = true,\n\
             \x20\x20size = {{ {pw}, {ph} }},\n\
             }})\n\
             \n\
             -- Native GPUI Picture-in-Picture matching Omarchy's +pip treatment.\n\
             o.window({{ class = \"{pip_cls}\" }}, {{ tag = \"+pip\" }})\n\
             o.window({{ class = \"{pip_cls}\" }}, {{\n\
             \x20\x20float = true,\n\
             \x20\x20pin = {pin_bool},\n\
             \x20\x20size = {{ {iw}, {ih} }},\n\
             \x20\x20keep_aspect_ratio = true,\n\
             \x20\x20border_size = 0,\n\
             \x20\x20[\"hyprbars:no_bar\"] = true,\n\
             \x20\x20move = {{ \"{mx}\", \"{my}\" }},\n\
             }})\n\
             \n\
             -- Chromium native Wayland Passkeys & Security Keys WebAuthn sheet.\n\
             o.window({{ title = \"{passkeys_title}\" }}, {{\n\
             \x20\x20float = true,\n\
             \x20\x20center = true,\n\
             }})\n",
            pw = self.peek_size[0],
            ph = self.peek_size[1],
            iw = self.pip_size[0],
            ih = self.pip_size[1],
        ))
    }

    /// Render validated Hyprland 0.57+ block `windowrule { ... }` syntax.
    pub fn render_hyprland_057_conf(&self) -> Result<String, OmarchyError> {
        self.validate()?;
        let (mx, my) = self.pip_move_expr();
        let pin_state = if self.pip_pin_across_workspaces {
            "on"
        } else {
            "off"
        };

        Ok(format!(
            "# Omasium Hyprland 0.57+ window rules (generated by omasium-omarchy)\n\
             \n\
             windowrule {{\n\
             \x20\x20name = omasium-peek\n\
             \x20\x20match:class = ^{peek}$\n\
             \x20\x20float = on\n\
             \x20\x20center = on\n\
             \x20\x20size = {pw} {ph}\n\
             }}\n\
             \n\
             windowrule {{\n\
             \x20\x20name = omasium-pip\n\
             \x20\x20match:class = ^{pip}$\n\
             \x20\x20tag = +pip\n\
             \x20\x20float = on\n\
             \x20\x20pin = {pin_state}\n\
             \x20\x20size = {iw} {ih}\n\
             \x20\x20keep_aspect_ratio = on\n\
             \x20\x20border_size = 0\n\
             \x20\x20hyprbars:no_bar = on\n\
             \x20\x20move = {mx} {my}\n\
             }}\n\
             \n\
             windowrule {{\n\
             \x20\x20name = omasium-passkeys-dialog\n\
             \x20\x20match:title = {passkeys}\n\
             \x20\x20float = on\n\
             \x20\x20center = on\n\
             }}\n",
            peek = self.peek_app_id,
            pw = self.peek_size[0],
            ph = self.peek_size[1],
            pip = self.pip_app_id,
            iw = self.pip_size[0],
            ih = self.pip_size[1],
            passkeys = self.passkeys_title_regex,
        ))
    }
}

fn normalize_address(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("0x") || trimmed.starts_with("0X") {
        format!("0x{}", trimmed[2..].to_ascii_lowercase())
    } else {
        format!("0x{}", trimmed.to_ascii_lowercase())
    }
}

fn validate_hyprland_address(raw: &str) -> Result<String, OmarchyError> {
    let norm = normalize_address(raw);
    let hex_part = norm.strip_prefix("0x").unwrap_or("");
    if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(OmarchyError::HyprlandCommandFailed(format!(
            "invalid Hyprland window address `{raw}`"
        )));
    }
    Ok(norm)
}

fn check_dispatch_ok(reply: &str) -> Result<(), OmarchyError> {
    let trimmed = reply.trim();
    if trimmed == "ok" {
        Ok(())
    } else {
        Err(OmarchyError::HyprlandCommandFailed(trimmed.to_owned()))
    }
}

fn check_batch_dispatch_ok(reply: &str) -> Result<(), OmarchyError> {
    let parts: Vec<&str> = reply
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if !parts.is_empty() && parts.iter().all(|line| *line == "ok") {
        Ok(())
    } else {
        Err(OmarchyError::HyprlandCommandFailed(reply.trim().to_owned()))
    }
}

fn validate_matcher_token(field: &str, value: &str) -> Result<(), OmarchyError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(OmarchyError::InvalidWindowRule(format!(
            "`{field}` cannot be empty"
        )));
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c == '\n' || c == '\r' || c == ';')
    {
        return Err(OmarchyError::InvalidWindowRule(format!(
            "`{field}` contains forbidden control or separator characters"
        )));
    }
    Ok(())
}

fn lua_escape(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

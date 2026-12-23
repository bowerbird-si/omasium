//! Embedded Omarchy default agent terminal tab (`Ctrl+Alt+A`, `docs/right-panel.md` §2.5).
//!
//! Design invariants:
//! - **Zero custom LLM chat UI, zero API keys, zero 3-way scope switcher.**
//! - **Lazy-spawned (0 MiB RAM until opened):** no PTY or child process starts until the
//!   user explicitly opens the `Agent` tab or presses `Ctrl+Alt+A`.
//! - Launches Omarchy's configured default agent (`omarchy agent --inline` reading
//!   `~/.config/omarchy/defaults/agent` via `omarchy-default-agent`).
//! - Injects the single unified scope (`OMASIUM_SOCKET`, `OMASIUM_SESSION_TOKEN`,
//!   `OMASIUM_TAB_ID`, `OMASIUM_WORKSPACE`, `OMASIUM_PROJECT_DIR`) with `cwd` in the
//!   workspace's linked project folder (falling back to `agent.fallback_dir`, e.g. `~/Work`).
//! - Shows a clean `Choose default agent` fallback (`omarchy-shell omarchy.agents open`)
//!   when no default agent is configured or the command is unavailable.
//! - Supports `Pop out ↗` handoff to a Hyprland-tiled terminal (`--continue`).

use std::env;
use std::ffi::CStr;
use std::fs;
use std::io::{Read, Write};
use std::ops::Range;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use gpui::{
    AnyElement, ClipboardItem, Context, FocusHandle, FontStyle, FontWeight, HighlightStyle, Hsla,
    KeyDownEvent, Role, ScrollDelta, ScrollEvent, StrikethroughStyle, StyledText, UnderlineStyle,
    div, prelude::*, px, rgb,
};
use omasium_config::AgentConfig;
use omasium_notes::expand_notes_dir;

use crate::{Shell, Theme};

use super::icons::{Icon, icon_svg, keybind_tooltip};
pub use super::terminal_vt::{
    AnsiCellStyle, AnsiColor, MouseTrackingMode, StyledTerminalLine, TerminalEmulator,
    TerminalRenderSnapshot,
};

/// Unified launch scope injected into `omarchy agent --inline` (`docs/right-panel.md` §2.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentLaunchContext {
    pub socket_path: PathBuf,
    pub session_token: Option<String>,
    pub tab_id: String,
    pub workspace: String,
    pub project_dir: PathBuf,
    pub is_private: bool,
}

impl AgentLaunchContext {
    /// Build unified scope env vars (`OMASIUM_SOCKET`, `OMASIUM_SESSION_TOKEN`,
    /// `OMASIUM_TAB_ID`, `OMASIUM_WORKSPACE`, `OMASIUM_PROJECT_DIR`).
    ///
    /// Per `docs/right-panel.md` §2.5, Private windows suspend `OMASIUM_SESSION_TOKEN`.
    #[must_use]
    pub fn env_pairs(&self) -> Vec<(String, String)> {
        let mut pairs = vec![
            (
                "OMASIUM_SOCKET".to_owned(),
                self.socket_path.display().to_string(),
            ),
            ("OMASIUM_TAB_ID".to_owned(), self.tab_id.clone()),
            ("OMASIUM_WORKSPACE".to_owned(), self.workspace.clone()),
            (
                "OMASIUM_PROJECT_DIR".to_owned(),
                self.project_dir.display().to_string(),
            ),
            ("TERM".to_owned(), "xterm-256color".to_owned()),
            ("COLORTERM".to_owned(), "truecolor".to_owned()),
        ];
        if !self.is_private
            && let Some(ref token) = self.session_token
            && !token.is_empty()
        {
            pairs.push(("OMASIUM_SESSION_TOKEN".to_owned(), token.clone()));
        }
        pairs
    }
}

/// Resolve the default local broker socket path (`$XDG_RUNTIME_DIR/omasium/broker.sock`).
#[must_use]
pub fn default_omasium_socket_path() -> PathBuf {
    if let Some(runtime) = env::var_os("XDG_RUNTIME_DIR")
        && !runtime.is_empty()
    {
        return PathBuf::from(runtime).join("omasium/broker.sock");
    }
    PathBuf::from("/tmp/omasium-broker.sock")
}

/// Resolve the effective `cwd` (`OMASIUM_PROJECT_DIR`) from an optional linked project
/// directory and `agent.fallback_dir`, falling back cleanly to `$HOME` or `/tmp`.
#[must_use]
pub fn resolve_agent_project_dir(linked_repo: Option<&str>, fallback_dir: &str) -> PathBuf {
    if let Some(repo) = linked_repo
        && !repo.trim().is_empty()
    {
        let candidate = expand_notes_dir(repo);
        if candidate.is_dir() {
            return candidate;
        }
    }
    let fallback = expand_notes_dir(fallback_dir);
    if fallback.is_dir() {
        return fallback;
    }
    if let Some(home) = env::home_dir()
        && home.is_dir()
    {
        return home;
    }
    env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp"))
}

/// Read Omarchy's configured default coding agent from `~/.config/omarchy/defaults/agent`
/// (matching `/usr/share/omarchy/bin/omarchy-default-agent`).
#[must_use]
pub fn detect_omarchy_default_agent() -> Option<String> {
    let path = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|h| h.join(".config")))
        .map(|cfg| cfg.join("omarchy/defaults/agent"))?;
    read_default_agent_file(&path)
}

#[must_use]
pub fn read_default_agent_file(path: &Path) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    let agent = content.lines().next()?.trim();
    (!agent.is_empty()).then(|| agent.to_owned())
}

/// Check if an executable name (or absolute path) exists on `$PATH`.
#[must_use]
pub fn command_exists_on_path(program: &str) -> bool {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return false;
    }
    let direct = Path::new(trimmed);
    if direct.components().count() > 1 {
        return direct.is_file();
    }
    let Some(path_var) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&path_var).any(|dir| dir.join(trimmed).is_file())
}

/// Parse a configured agent command string (e.g. `"omarchy agent --inline"`) into
/// `(program, args)`.
#[must_use]
pub fn parse_agent_command(cmd: &str) -> Option<(String, Vec<String>)> {
    let mut parts = cmd.split_whitespace();
    let program = parts.next()?.to_owned();
    let args = parts.map(str::to_owned).collect();
    Some((program, args))
}

fn resolve_ansi_color(color: AnsiColor, theme: &Theme) -> u32 {
    match color {
        AnsiColor::Rgb(hex) => hex,
        AnsiColor::Indexed(idx) if idx < 16 => theme.ansi[idx as usize],
        AnsiColor::Indexed(idx) if idx < 232 => {
            let n = idx - 16;
            let cube = |v: u8| -> u32 { if v == 0 { 0 } else { 55 + u32::from(v) * 40 } };
            let r = cube(n / 36);
            let g = cube((n / 6) % 6);
            let b = cube(n % 6);
            (r << 16) | (g << 8) | b
        }
        AnsiColor::Indexed(idx) => {
            let gray = 8 + u32::from(idx - 232) * 10;
            (gray << 16) | (gray << 8) | gray
        }
    }
}

/// Thin compatibility wrapper around [`TerminalEmulator`] preserving the legacy
/// `TerminalBuffer` helper API used in tests while backing the embedded agent
/// tab with a full 2D VT100/xterm/DEC/Kitty grid.
#[cfg(test)]
#[derive(Clone, Debug, Default)]
pub struct TerminalBuffer {
    inner: TerminalEmulator,
}

#[cfg(test)]
impl TerminalBuffer {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: TerminalEmulator::new(80, 28),
        }
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) {
        self.inner.push_bytes(bytes);
    }

    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        self.inner.plain_lines()
    }

    #[must_use]
    pub fn cursor_position(&self) -> (usize, usize) {
        self.inner.cursor_position()
    }

    #[must_use]
    pub fn styled_lines(&self) -> Vec<StyledTerminalLine> {
        let mut lines = self.inner.snapshot().lines;
        while lines.len() > 1
            && lines
                .last()
                .is_some_and(|l| l.text.is_empty() && l.spans.is_empty())
        {
            lines.pop();
        }
        lines
    }
}

/// Convert a GPUI `KeyDownEvent` into raw VT100/xterm/Kitty terminal bytes for the PTY master.
#[must_use]
#[allow(dead_code)]
pub fn key_event_to_pty_bytes(event: &KeyDownEvent) -> Option<Vec<u8>> {
    TerminalEmulator::default().encode_key_event(event)
}

/// Live POSIX PTY session hosting `omarchy agent --inline`.
struct PtySession {
    master_fd: OwnedFd,
    child: Child,
    cols: u16,
    rows: u16,
}

impl PtySession {
    fn spawn(
        program: &str,
        args: &[String],
        ctx: &AgentLaunchContext,
        cols: u16,
        rows: u16,
        buffer: Arc<Mutex<TerminalEmulator>>,
        wake_tx: async_channel::Sender<()>,
    ) -> Result<Self, String> {
        let (master_fd, slave_fd) = open_posix_pty(cols, rows)?;
        let slave_raw = slave_fd.as_raw_fd();

        let stdin_fd = dup_fd(slave_raw)?;
        let stdout_fd = dup_fd(slave_raw)?;
        let stderr_fd = dup_fd(slave_raw)?;

        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(&ctx.project_dir)
            .stdin(Stdio::from(stdin_fd))
            .stdout(Stdio::from(stdout_fd))
            .stderr(Stdio::from(stderr_fd));

        for (k, v) in ctx.env_pairs() {
            cmd.env(k, v);
        }
        if ctx.is_private {
            cmd.env_remove("OMASIUM_SESSION_TOKEN");
        }

        // SAFETY: `pre_exec` runs between `fork` and `exec` using async-signal-safe syscalls only.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let _ = libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }

        let child = cmd
            .spawn()
            .map_err(|err| format!("failed to spawn `{program}`: {err}"))?;
        drop(slave_fd);

        let reader_fd = dup_fd(master_fd.as_raw_fd())?;
        let reply_fd = dup_fd(master_fd.as_raw_fd())?;
        thread::Builder::new()
            .name("omasium-agent-pty".into())
            .spawn(move || {
                let mut reader = std::fs::File::from(reader_fd);
                let mut reply_writer = std::fs::File::from(reply_fd);
                let mut chunk = [0u8; 8192];
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            let replies = if let Ok(mut guard) = buffer.lock() {
                                guard.push_bytes(&chunk[..n]);
                                guard.drain_responses()
                            } else {
                                Vec::new()
                            };
                            for reply in replies {
                                let _ = reply_writer.write_all(&reply);
                            }
                            let _ = wake_tx.try_send(());
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                let _ = wake_tx.try_send(());
            })
            .map_err(|err| format!("failed to start PTY reader thread: {err}"))?;

        Ok(Self {
            master_fd,
            child,
            cols,
            rows,
        })
    }

    fn write_bytes(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        // SAFETY: `master_fd` is a valid owned file descriptor while `PtySession` is alive.
        let dup = match dup_fd(self.master_fd.as_raw_fd()) {
            Ok(fd) => fd,
            Err(_) => return,
        };
        let mut writer = std::fs::File::from(dup);
        let _ = writer.write_all(bytes);
    }

    fn resize(&mut self, cols: u16, rows: u16, xpixel: u16, ypixel: u16) -> bool {
        let cols = cols.max(20);
        let rows = rows.max(6);
        if self.cols == cols && self.rows == rows {
            return false;
        }
        self.cols = cols;
        self.rows = rows;
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: xpixel,
            ws_ypixel: ypixel,
        };
        // SAFETY: valid PTY master fd and initialized `winsize`.
        unsafe {
            let _ = libc::ioctl(self.master_fd.as_raw_fd(), libc::TIOCSWINSZ, &ws);
        }
        true
    }

    fn is_exited(&mut self) -> Option<i32> {
        self.child
            .try_wait()
            .ok()
            .flatten()
            .map(|status| status.code().unwrap_or(-1))
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let pid = self.child.id() as libc::pid_t;
        // SAFETY: cleanly notify child process group on teardown so no orphans survive.
        unsafe {
            let _ = libc::kill(-pid, libc::SIGHUP);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn open_posix_pty(cols: u16, rows: u16) -> Result<(OwnedFd, OwnedFd), String> {
    // SAFETY: standard POSIX PTY open sequence.
    let master_raw = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    if master_raw < 0 {
        return Err(format!(
            "posix_openpt failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: newly created valid fd.
    let master_fd = unsafe { OwnedFd::from_raw_fd(master_raw) };
    unsafe {
        if libc::grantpt(master_fd.as_raw_fd()) != 0 {
            return Err(format!(
                "grantpt failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        if libc::unlockpt(master_fd.as_raw_fd()) != 0 {
            return Err(format!(
                "unlockpt failed: {}",
                std::io::Error::last_os_error()
            ));
        }
    }

    let mut name_buf = [0 as libc::c_char; 256];
    // SAFETY: buffer is 256 bytes and null-terminated on success.
    let rc =
        unsafe { libc::ptsname_r(master_fd.as_raw_fd(), name_buf.as_mut_ptr(), name_buf.len()) };
    if rc != 0 {
        return Err(format!("ptsname_r failed (errno {rc})"));
    }
    // SAFETY: `ptsname_r` returned 0 so `name_buf` contains a valid C string.
    let slave_cstr = unsafe { CStr::from_ptr(name_buf.as_ptr()) };
    let slave_raw = unsafe { libc::open(slave_cstr.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
    if slave_raw < 0 {
        return Err(format!(
            "open slave pty failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: newly opened valid slave fd.
    let slave_fd = unsafe { OwnedFd::from_raw_fd(slave_raw) };

    let ws = libc::winsize {
        ws_row: rows.max(6),
        ws_col: cols.max(20),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        let _ = libc::ioctl(master_fd.as_raw_fd(), libc::TIOCSWINSZ, &ws);
    }

    Ok((master_fd, slave_fd))
}

fn dup_fd(raw: RawFd) -> Result<OwnedFd, String> {
    // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` duplicates an existing valid fd atomically with CLOEXEC.
    let fd = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return Err(format!(
            "fcntl(F_DUPFD_CLOEXEC) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: newly duplicated valid fd.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Lifecycle state of the lazy-spawned `Agent` tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    /// Never opened yet — 0 PTYs, 0 MiB overhead (`docs/right-panel.md` §2.5).
    Idle,
    /// No default Omarchy agent configured or command binary unavailable on `PATH`.
    Unavailable { reason: String },
    /// Live PTY session running `omarchy agent --inline`.
    Running {
        agent_name: String,
        pinned_tab_id: String,
        pinned_workspace: String,
        project_dir: PathBuf,
        private_suspended: bool,
    },
    /// Session exited cleanly or with a non-zero exit code; user can restart.
    Exited {
        agent_name: String,
        code: i32,
        project_dir: PathBuf,
    },
}

/// Window-level controller for the lazy `Agent` tab PTY (`docs/right-panel.md` §2.5).
pub struct AgentTabController {
    status: AgentStatus,
    pty: Option<PtySession>,
    buffer: Arc<Mutex<TerminalEmulator>>,
    last_context: Option<AgentLaunchContext>,
    search_open: bool,
    search_query: String,
    _wake_task: Option<gpui::Task<()>>,
}

impl Default for AgentTabController {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentTabController {
    /// Construct an idle controller with zero spawned processes or threads.
    #[must_use]
    pub fn new() -> Self {
        Self {
            status: AgentStatus::Idle,
            pty: None,
            buffer: Arc::new(Mutex::new(TerminalEmulator::new(80, 28))),
            last_context: None,
            search_open: false,
            search_query: String::new(),
            _wake_task: None,
        }
    }

    #[must_use]
    pub fn status(&self) -> &AgentStatus {
        &self.status
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        matches!(self.status, AgentStatus::Running { .. }) && self.pty.is_some()
    }

    /// Lazily start the `Agent` tab ONLY when first opened (or explicitly restarted).
    ///
    /// Never tears down or restarts an already-running session on browser tab switch!
    pub fn ensure_started(
        &mut self,
        config: &AgentConfig,
        ctx: AgentLaunchContext,
        cols: u16,
        rows: u16,
        window: &mut gpui::Window,
        cx: &mut Context<Shell>,
    ) {
        if self.is_running() {
            return;
        }
        self.start_fresh(config, ctx, cols, rows, window, cx);
    }

    /// Force-restart the agent session cleanly.
    pub fn start_fresh(
        &mut self,
        config: &AgentConfig,
        ctx: AgentLaunchContext,
        cols: u16,
        rows: u16,
        window: &mut gpui::Window,
        cx: &mut Context<Shell>,
    ) {
        self.shutdown();
        self.last_context = Some(ctx.clone());

        let Some((program, args)) = parse_agent_command(&config.command) else {
            self.status = AgentStatus::Unavailable {
                reason: "Configured agent.command is empty.".into(),
            };
            return;
        };

        let is_default_omarchy = program == "omarchy" || program == "omarchy-agent";
        let default_agent = detect_omarchy_default_agent();

        if is_default_omarchy && default_agent.is_none() {
            self.status = AgentStatus::Unavailable {
                reason:
                    "No default Omarchy coding agent selected in ~/.config/omarchy/defaults/agent."
                        .into(),
            };
            return;
        }
        if !command_exists_on_path(&program) {
            self.status = AgentStatus::Unavailable {
                reason: format!("`{program}` is not installed or not on PATH."),
            };
            return;
        }

        let agent_name = default_agent.unwrap_or_else(|| program.clone());
        let (wake_tx, wake_rx) = async_channel::bounded::<()>(1);

        if let Ok(mut buf) = self.buffer.lock() {
            buf.clear();
            let _ = buf.resize(cols.max(20) as usize, rows.max(6) as usize, 0, 0);
        }

        match PtySession::spawn(
            &program,
            &args,
            &ctx,
            cols,
            rows,
            Arc::clone(&self.buffer),
            wake_tx,
        ) {
            Ok(pty) => {
                let task = cx.spawn_in(window, async move |this, cx| {
                    while wake_rx.recv().await.is_ok() {
                        if this
                            .update(cx, |shell, cx| {
                                shell.poll_agent_status(cx);
                                cx.notify();
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                });
                self.pty = Some(pty);
                self._wake_task = Some(task);
                self.status = AgentStatus::Running {
                    agent_name,
                    pinned_tab_id: ctx.tab_id,
                    pinned_workspace: ctx.workspace,
                    project_dir: ctx.project_dir,
                    private_suspended: ctx.is_private,
                };
            }
            Err(reason) => {
                self.status = AgentStatus::Unavailable { reason };
            }
        }
    }

    pub fn poll_exit(&mut self) {
        if let Some(pty) = &mut self.pty
            && let Some(code) = pty.is_exited()
        {
            let (agent_name, project_dir) = match &self.status {
                AgentStatus::Running {
                    agent_name,
                    project_dir,
                    ..
                } => (agent_name.clone(), project_dir.clone()),
                _ => ("agent".to_owned(), PathBuf::from(".")),
            };
            self.pty = None;
            self.status = AgentStatus::Exited {
                agent_name,
                code,
                project_dir,
            };
        }
    }

    pub(crate) fn input_destination(&self) -> Option<(u32, String)> {
        let AgentStatus::Running {
            agent_name,
            private_suspended: false,
            ..
        } = &self.status
        else {
            return None;
        };
        Some((self.pty.as_ref()?.child.id(), agent_name.clone()))
    }

    pub fn write_bytes(&self, bytes: &[u8]) {
        if let Some(pty) = &self.pty {
            pty.write_bytes(bytes);
        }
    }

    pub fn take_pending_clipboard(&self) -> Option<String> {
        self.buffer
            .lock()
            .ok()
            .and_then(|mut b| b.take_pending_clipboard())
    }

    pub fn notify_focus(&self, focused: bool) {
        if let Ok(buf) = self.buffer.lock()
            && let Some(seq) = buf.encode_focus(focused)
        {
            self.write_bytes(&seq);
        }
    }

    #[must_use]
    pub fn copy_visible_text(&self) -> String {
        self.buffer
            .lock()
            .map(|b| b.copy_visible_text())
            .unwrap_or_default()
    }

    pub fn paste_text(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let encoded = self
            .buffer
            .lock()
            .map(|mut b| {
                b.scroll_to_bottom();
                b.encode_paste(text)
            })
            .unwrap_or_else(|_| text.as_bytes().to_vec());
        self.write_bytes(&encoded);
    }

    pub fn scroll_viewport(&self, delta_lines: isize) {
        if let Ok(mut buf) = self.buffer.lock() {
            buf.scroll_viewport(delta_lines);
        }
    }

    pub fn scroll_to_bottom(&self) {
        if let Ok(mut buf) = self.buffer.lock() {
            buf.scroll_to_bottom();
        }
    }

    pub fn handle_scroll_event(&self, event: &ScrollEvent, line_height: f32) -> bool {
        let delta_lines: isize = match event.delta {
            ScrollDelta::Lines(d) => d.y.round() as isize * 3,
            ScrollDelta::Pixels(d) => {
                let lh = line_height.max(12.0);
                (f32::from(d.y) / lh).round() as isize
            }
        };
        if delta_lines == 0 {
            return false;
        }
        if let Ok(mut buf) = self.buffer.lock() {
            if buf.mouse_tracking_mode() != MouseTrackingMode::None {
                let btn = if delta_lines > 0 { 64u8 } else { 65u8 };
                if let Some(seq) = buf.encode_sgr_mouse(btn, 1, 1, true) {
                    drop(buf);
                    self.write_bytes(&seq);
                    return true;
                }
            }
            buf.scroll_viewport(delta_lines);
            return true;
        }
        false
    }

    #[must_use]
    pub fn encode_key_event(&self, event: &KeyDownEvent) -> Option<Vec<u8>> {
        self.buffer.lock().ok().and_then(|mut b| {
            let encoded = b.encode_key_event(event)?;
            b.scroll_to_bottom();
            Some(encoded)
        })
    }

    pub fn toggle_search(&mut self) {
        self.search_open = !self.search_open;
        if !self.search_open {
            self.search_query.clear();
        }
    }

    pub fn close_search(&mut self) {
        self.search_open = false;
        self.search_query.clear();
    }

    #[must_use]
    pub fn search_open(&self) -> bool {
        self.search_open
    }

    #[must_use]
    pub fn search_query(&self) -> &str {
        &self.search_query
    }

    pub fn push_search_text(&mut self, text: &str) {
        self.search_query.push_str(text);
    }

    pub fn pop_search_char(&mut self) {
        self.search_query.pop();
    }

    pub fn resize_for_pixels(&mut self, width_px: f32, height_px: f32, font_size: f32) {
        let cell_font = (font_size - 0.5).max(11.0).round();
        let char_w = (cell_font * 0.62).max(6.0);
        let line_h = (cell_font * 1.35).round().max(16.0);
        let usable_w = (width_px - 20.0).max(120.0);
        let usable_h = (height_px - 80.0).max(120.0);
        let cols = (usable_w / char_w).floor().clamp(20.0, 500.0) as u16;
        let rows = (usable_h / line_h).floor().clamp(6.0, 200.0) as u16;
        let xpixel = usable_w.round().clamp(0.0, u16::MAX as f32) as u16;
        let ypixel = usable_h.round().clamp(0.0, u16::MAX as f32) as u16;

        let in_band_report = self.buffer.lock().ok().and_then(|mut b| {
            b.resize(
                cols as usize,
                rows as usize,
                u32::from(xpixel),
                u32::from(ypixel),
            )
        });

        if let Some(pty) = &mut self.pty {
            pty.resize(cols, rows, xpixel, ypixel);
            if let Some(seq) = in_band_report {
                pty.write_bytes(&seq);
            }
        }
    }

    pub fn shutdown(&mut self) {
        self._wake_task = None;
        self.pty = None;
        self.search_open = false;
        self.search_query.clear();
        self.status = AgentStatus::Idle;
    }

    #[must_use]
    #[allow(dead_code)]
    pub fn visible_lines(&self) -> Vec<String> {
        self.buffer
            .lock()
            .map(|b| b.plain_lines())
            .unwrap_or_default()
    }

    #[must_use]
    fn render_snapshot(&self) -> (TerminalRenderSnapshot, Vec<(usize, Range<usize>)>) {
        let Ok(buf) = self.buffer.lock() else {
            return (
                TerminalRenderSnapshot {
                    lines: Vec::new(),
                    cursor: None,
                    title: None,
                    alt_screen: false,
                    scrollback_len: 0,
                    viewport_offset: 0,
                    cols: 80,
                    rows: 28,
                },
                Vec::new(),
            );
        };
        let snap = buf.snapshot();
        let hits = if self.search_open && !self.search_query.trim().is_empty() {
            buf.search_visible(&self.search_query)
        } else {
            Vec::new()
        };
        (snap, hits)
    }

    /// Launch `omarchy-shell omarchy.agents open` detached (`Choose default agent` button).
    pub fn launch_choose_default_agent() -> bool {
        Command::new("omarchy-shell")
            .args(["omarchy.agents", "open"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    }

    /// Hand off the session (`--continue`) to a standalone Hyprland-tiled terminal (`Pop out ↗`).
    pub fn pop_out_session(&self, config: &AgentConfig) -> bool {
        let Some(ctx) = &self.last_context else {
            return false;
        };
        let mut cmd = if command_exists_on_path("omarchy") {
            let mut c = Command::new("omarchy");
            c.args(["agent", "--continue"]);
            c
        } else if let Some((prog, args)) = parse_agent_command(&config.command) {
            let mut c = Command::new(prog);
            c.args(args);
            c
        } else {
            return false;
        };
        cmd.current_dir(&ctx.project_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (k, v) in ctx.env_pairs() {
            cmd.env(k, v);
        }
        cmd.spawn().is_ok()
    }
}

fn abbreviate_home_path(path: &Path) -> String {
    if let Some(home) = env::home_dir()
        && let Ok(rel) = path.strip_prefix(&home)
    {
        let rel_str = rel.display().to_string();
        return if rel_str.is_empty() {
            "~".to_owned()
        } else {
            format!("~/{rel_str}")
        };
    }
    path.display().to_string()
}

fn ansi_style_to_highlight(style: AnsiCellStyle, theme: &Theme) -> HighlightStyle {
    let mut fg_rgb = style.fg.map(|c| resolve_ansi_color(c, theme));
    let mut bg_rgb = style.bg.map(|c| resolve_ansi_color(c, theme));
    if style.inverse {
        let swapped_fg = bg_rgb.unwrap_or(theme.background);
        let swapped_bg = fg_rgb.unwrap_or(theme.foreground);
        fg_rgb = Some(swapped_fg);
        bg_rgb = Some(swapped_bg);
    }
    let mut hl = HighlightStyle::default();
    if let Some(fg) = fg_rgb {
        let mut hsla: Hsla = rgb(fg).into();
        if style.dim {
            hsla = hsla.opacity(0.65);
        }
        hl.color = Some(hsla);
    } else if style.dim {
        hl.color = Some(rgb(theme.muted).into());
    }
    if let Some(bg) = bg_rgb {
        hl.background_color = Some(rgb(bg).into());
    }
    if style.hidden {
        let mask_bg = bg_rgb.unwrap_or(theme.background);
        hl.color = Some(rgb(mask_bg).into());
    }
    if style.bold {
        hl.font_weight = Some(FontWeight::BOLD);
    }
    if style.italic {
        hl.font_style = Some(FontStyle::Italic);
    }
    if style.underline {
        hl.underline = Some(UnderlineStyle {
            thickness: px(1.),
            color: hl.color,
            wavy: false,
        });
    }
    if style.strikethrough {
        hl.strikethrough = Some(StrikethroughStyle {
            thickness: px(1.),
            color: hl.color,
        });
    }
    hl
}

fn overlay_highlight_span(
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    range: Range<usize>,
    style: HighlightStyle,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut updated = Vec::with_capacity(highlights.len() + 2);
    let mut inserted = false;
    for (r, st) in highlights {
        if r.end <= range.start {
            updated.push((r, st));
        } else if r.start >= range.end {
            if !inserted {
                updated.push((range.clone(), style));
                inserted = true;
            }
            updated.push((r, st));
        } else {
            if r.start < range.start {
                updated.push((r.start..range.start, st));
            }
            if !inserted {
                updated.push((range.clone(), style));
                inserted = true;
            }
            if r.end > range.end {
                updated.push((range.end..r.end, st));
            }
        }
    }
    if !inserted {
        updated.push((range, style));
    }
    updated
}

fn render_styled_terminal_line(
    line: StyledTerminalLine,
    cursor_col: Option<usize>,
    search_hits: &[Range<usize>],
    theme: &Theme,
) -> AnyElement {
    let mut text = line.text;
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = line
        .spans
        .into_iter()
        .map(|(range, style)| (range, ansi_style_to_highlight(style, theme)))
        .collect();

    if !search_hits.is_empty() {
        let hit_style = HighlightStyle {
            color: Some(rgb(theme.background).into()),
            background_color: Some(Hsla::from(rgb(theme.warning)).opacity(0.85)),
            font_weight: Some(FontWeight::SEMIBOLD),
            ..Default::default()
        };
        for hit in search_hits {
            if hit.end <= text.len()
                && text.is_char_boundary(hit.start)
                && text.is_char_boundary(hit.end)
            {
                highlights = overlay_highlight_span(highlights, hit.clone(), hit_style);
            }
        }
    }

    if let Some(col) = cursor_col {
        let cursor_bg: Hsla = Hsla::from(rgb(theme.accent)).opacity(0.65);
        let cursor_style = HighlightStyle {
            color: Some(rgb(theme.background).into()),
            background_color: Some(cursor_bg),
            ..Default::default()
        };
        let char_count = text.chars().count();
        if col >= char_count {
            let pad = col - char_count;
            for _ in 0..pad {
                text.push(' ');
            }
            let start = text.len();
            text.push(' ');
            let end = text.len();
            highlights.push((start..end, cursor_style));
        } else if let Some((byte_start, ch)) = text.char_indices().nth(col) {
            let byte_end = byte_start + ch.len_utf8();
            highlights = overlay_highlight_span(highlights, byte_start..byte_end, cursor_style);
        }
    }

    if text.is_empty() {
        return div().child(" ").into_any_element();
    }
    if highlights.is_empty() {
        return div().child(text).into_any_element();
    }
    StyledText::new(text)
        .with_highlights(highlights)
        .into_any_element()
}

/// Render the minimal coding-agent PTY surface inside the Right Panel `Agent` tab.
pub fn render_agent_tab(
    agent: &AgentTabController,
    agent_focus: &FocusHandle,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    match agent.status() {
        AgentStatus::Idle => div()
            .flex_1()
            .min_h_0()
            .p(px(14.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .child(
                div()
                    .text_color(rgb(theme.muted))
                    .child("Starting Omarchy default agent…"),
            )
            .into_any_element(),

        AgentStatus::Unavailable { reason } => {
            let reason_text = reason.clone();
            div()
                .id("agent-unavailable")
                .flex_1()
                .min_h_0()
                .p(px(16.))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(theme.text_title()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.foreground))
                        .child("Omarchy Agent"),
                )
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(reason_text),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("agent-choose-default")
                                .role(Role::Button)
                                .aria_label("Choose default agent")
                                .cursor_pointer()
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(5.))
                                .bg(rgb(theme.accent))
                                .text_color(rgb(theme.background))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(theme.text_ui()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.choose_default_agent(cx);
                                }))
                                .child("Choose default agent"),
                        )
                        .child(
                            div()
                                .id("agent-retry")
                                .role(Role::Button)
                                .aria_label("Retry agent")
                                .cursor_pointer()
                                .px(px(8.))
                                .py(px(6.))
                                .rounded(px(5.))
                                .border_1()
                                .border_color(rgb(theme.hairline))
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.foreground))
                                .hover(|s| s.bg(rgb(theme.hover_fill())))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.restart_agent_tab(window, cx);
                                }))
                                .child("Retry"),
                        ),
                )
                .into_any_element()
        }

        AgentStatus::Running {
            agent_name,
            project_dir,
            ..
        }
        | AgentStatus::Exited {
            agent_name,
            project_dir,
            ..
        } => {
            let exited_code = match agent.status() {
                AgentStatus::Exited { code, .. } => Some(*code),
                _ => None,
            };
            let is_private_suspended = match agent.status() {
                AgentStatus::Running {
                    private_suspended, ..
                } => *private_suspended,
                _ => false,
            };
            let (snapshot, search_hits) = agent.render_snapshot();
            let dir_display = abbreviate_home_path(project_dir);
            let subheader_label = match (exited_code, snapshot.title.as_deref()) {
                (Some(code), _) => format!("{agent_name} · exited ({code}) · {dir_display}"),
                (None, Some(title)) => format!("{agent_name} · {title} · {dir_display}"),
                (None, None) => format!("{agent_name} · {dir_display}"),
            };
            let show_cursor = exited_code.is_none();
            let cursor_pos = show_cursor.then_some(snapshot.cursor).flatten();
            let viewport_offset = snapshot.viewport_offset;
            let total_search_hits = search_hits.len();
            let search_open = agent.search_open();
            let search_query = agent.search_query().to_owned();
            let focus_handle = agent_focus.clone();
            let cell_font = (theme.size - 0.5).max(11.0).round();
            let cell_lh = (cell_font * 1.35).round().max(16.0);
            let hover_bg = theme.hover_fill();

            div()
                .id("agent-terminal-pane")
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex_none()
                        .h(px(30.))
                        .pl(px(12.))
                        .pr(px(16.))
                        .border_b_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(theme.font_mono.clone())
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .child(subheader_label),
                        )
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .when(viewport_offset > 0, |row| {
                                    row.child(
                                        div()
                                            .id("agent-scroll-bottom")
                                            .role(Role::Button)
                                            .aria_label("Jump to live terminal bottom")
                                            .cursor_pointer()
                                            .h(px(22.))
                                            .px(px(6.))
                                            .rounded(px(5.))
                                            .bg(rgb(theme.wash))
                                            .border_1()
                                            .border_color(rgb(theme.hairline))
                                            .flex()
                                            .items_center()
                                            .text_size(px(theme.text_meta()))
                                            .text_color(rgb(theme.accent))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.agent_tab.scroll_to_bottom();
                                                cx.notify();
                                            }))
                                            .child(format!("↑{viewport_offset}")),
                                    )
                                })
                                .child(
                                    div()
                                        .id("agent-copy")
                                        .role(Role::Button)
                                        .aria_label("Copy visible terminal output")
                                        .cursor_pointer()
                                        .w(px(22.))
                                        .h(px(22.))
                                        .rounded(px(5.))
                                        .border_1()
                                        .border_color(rgb(theme.hairline))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .hover(move |s| s.bg(rgb(hover_bg)))
                                        .tooltip(keybind_tooltip(
                                            "Copy terminal output",
                                            Some("Ctrl+Shift+C"),
                                            theme,
                                        ))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let text = this.agent_tab.copy_visible_text();
                                            if !text.is_empty() {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    text,
                                                ));
                                                this.show_toast_bg(
                                                    "Copied agent terminal output",
                                                    cx,
                                                );
                                            }
                                        }))
                                        .child(icon_svg(Icon::Copy, 12., theme.muted)),
                                )
                                .child(
                                    div()
                                        .id("agent-search-toggle")
                                        .role(Role::Button)
                                        .aria_label("Search terminal output")
                                        .cursor_pointer()
                                        .w(px(22.))
                                        .h(px(22.))
                                        .rounded(px(5.))
                                        .border_1()
                                        .border_color(rgb(if search_open {
                                            theme.accent
                                        } else {
                                            theme.hairline
                                        }))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .hover(move |s| s.bg(rgb(hover_bg)))
                                        .tooltip(keybind_tooltip(
                                            "Find in terminal",
                                            Some("Ctrl+Shift+F"),
                                            theme,
                                        ))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.agent_tab.toggle_search();
                                            this.focus_agent_terminal(window, cx);
                                        }))
                                        .child(icon_svg(
                                            Icon::Search,
                                            12.,
                                            if search_open {
                                                theme.accent
                                            } else {
                                                theme.muted
                                            },
                                        )),
                                )
                                .child(
                                    div()
                                        .id("agent-restart")
                                        .role(Role::Button)
                                        .aria_label("Restart agent")
                                        .cursor_pointer()
                                        .w(px(22.))
                                        .h(px(22.))
                                        .rounded(px(5.))
                                        .border_1()
                                        .border_color(rgb(theme.hairline))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .hover(move |s| s.bg(rgb(hover_bg)))
                                        .tooltip(keybind_tooltip("Restart agent", None, theme))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.restart_agent_tab(window, cx);
                                        }))
                                        .child(icon_svg(Icon::Reload, 13., theme.muted)),
                                )
                                .child(
                                    div()
                                        .id("agent-popout")
                                        .role(Role::Button)
                                        .aria_label("Pop out agent terminal")
                                        .cursor_pointer()
                                        .h(px(22.))
                                        .px(px(8.))
                                        .rounded(px(5.))
                                        .border_1()
                                        .border_color(rgb(theme.hairline))
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .text_size(px(theme.text_meta()))
                                        .text_color(rgb(theme.accent))
                                        .hover(move |s| s.bg(rgb(hover_bg)))
                                        .tooltip(keybind_tooltip(
                                            "Pop out to terminal",
                                            None,
                                            theme,
                                        ))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.pop_out_agent_tab(cx);
                                        }))
                                        .child("Pop out")
                                        .child(icon_svg(Icon::ExternalLink, 12., theme.accent)),
                                ),
                        ),
                )
                .when(search_open, |pane| {
                    let count_label = if search_query.is_empty() {
                        "Type to search · Esc closes".to_owned()
                    } else if total_search_hits == 1 {
                        "1 match".to_owned()
                    } else {
                        format!("{total_search_hits} matches")
                    };
                    pane.child(
                        div()
                            .id("agent-search-bar")
                            .flex_none()
                            .h(px(26.))
                            .px(px(10.))
                            .bg(rgb(theme.wash))
                            .border_b_1()
                            .border_color(rgb(theme.hairline))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_family(theme.font_mono.clone())
                                    .text_size(px(theme.text_meta()))
                                    .text_color(rgb(if search_query.is_empty() {
                                        theme.muted
                                    } else {
                                        theme.foreground
                                    }))
                                    .child(if search_query.is_empty() {
                                        "Find in terminal…".to_owned()
                                    } else {
                                        search_query
                                    }),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(theme.text_meta()))
                                    .text_color(rgb(theme.muted))
                                    .child(count_label),
                            ),
                    )
                })
                .when(is_private_suspended, |pane| {
                    pane.child(
                        div()
                            .flex_none()
                            .px(px(10.))
                            .py(px(5.))
                            .bg(rgb(theme.wash))
                            .border_b_1()
                            .border_color(rgb(theme.hairline))
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.warning))
                            .child("Private tab · page access paused"),
                    )
                })
                .child(
                    div()
                        .id("agent-pty-screen")
                        .track_focus(&focus_handle)
                        .tab_stop(true)
                        .flex_1()
                        .min_h_0()
                        .overflow_hidden()
                        .p(px(10.))
                        .bg(rgb(theme.background))
                        .font_family(theme.font_mono.clone())
                        .text_size(px(cell_font))
                        .line_height(px(cell_lh))
                        .text_color(rgb(theme.foreground))
                        .flex()
                        .flex_col()
                        .on_scroll(cx.listener(move |this, event: &ScrollEvent, _, cx| {
                            if this.agent_tab.handle_scroll_event(event, cell_lh) {
                                cx.notify();
                            }
                            cx.stop_propagation();
                        }))
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                this.focus_agent_terminal(window, cx);
                                this.agent_tab.notify_focus(true);
                            }),
                        )
                        .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                            let ks = &event.keystroke;
                            if ks.modifiers.control && ks.modifiers.shift && !ks.modifiers.alt {
                                match ks.key.to_ascii_lowercase().as_str() {
                                    "c" => {
                                        let text = this.agent_tab.copy_visible_text();
                                        if !text.is_empty() {
                                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                                            this.show_toast_bg("Copied agent terminal output", cx);
                                        }
                                        cx.stop_propagation();
                                        return;
                                    }
                                    "v" => {
                                        if let Some(text) =
                                            cx.read_from_clipboard().and_then(|item| item.text())
                                        {
                                            this.agent_tab.paste_text(&text);
                                            cx.notify();
                                        }
                                        cx.stop_propagation();
                                        return;
                                    }
                                    "f" => {
                                        this.agent_tab.toggle_search();
                                        cx.notify();
                                        cx.stop_propagation();
                                        return;
                                    }
                                    _ => {}
                                }
                            }
                            if this.agent_tab.search_open() {
                                match ks.key.as_str() {
                                    "escape" | "enter" => {
                                        this.agent_tab.close_search();
                                        cx.notify();
                                    }
                                    "backspace" => {
                                        this.agent_tab.pop_search_char();
                                        cx.notify();
                                    }
                                    _ if !ks.modifiers.control && !ks.modifiers.alt => {
                                        if let Some(ch) =
                                            ks.key_char.as_deref().filter(|s| !s.is_empty())
                                        {
                                            this.agent_tab.push_search_text(ch);
                                            cx.notify();
                                        }
                                    }
                                    _ => {}
                                }
                                cx.stop_propagation();
                                return;
                            }
                            if ks.modifiers.shift && !ks.modifiers.control && !ks.modifiers.alt {
                                match ks.key.as_str() {
                                    "pageup" => {
                                        this.agent_tab.scroll_viewport(12);
                                        cx.notify();
                                        cx.stop_propagation();
                                        return;
                                    }
                                    "pagedown" => {
                                        this.agent_tab.scroll_viewport(-12);
                                        cx.notify();
                                        cx.stop_propagation();
                                        return;
                                    }
                                    _ => {}
                                }
                            }
                            if let Some(bytes) = this.agent_tab.encode_key_event(event) {
                                this.write_agent_input(&bytes);
                                cx.notify();
                                cx.stop_propagation();
                            }
                        }))
                        .children(snapshot.lines.into_iter().enumerate().map(|(idx, line)| {
                            let active_col = cursor_pos.and_then(|(r, c)| (r == idx).then_some(c));
                            let row_hits: Vec<Range<usize>> = search_hits
                                .iter()
                                .filter_map(|(r, range)| (*r == idx).then_some(range.clone()))
                                .collect();
                            div()
                                .id(("pty-line", idx))
                                .flex_none()
                                .min_h(px(cell_lh))
                                .child(render_styled_terminal_line(
                                    line, active_col, &row_hits, theme,
                                ))
                        }))
                        .when_some(exited_code, |scr, code| {
                            scr.child(
                                div()
                                    .mt(px(8.))
                                    .text_size(px(theme.text_meta()))
                                    .text_color(rgb(theme.muted))
                                    .child(format!(
                                        "[Agent exited with status {code} · click ↻ to restart]"
                                    )),
                            )
                        }),
                )
                .into_any_element()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_controller_starts_lazy_idle_with_zero_process_overhead() {
        let ctrl = AgentTabController::new();
        assert_eq!(ctrl.status(), &AgentStatus::Idle);
        assert!(!ctrl.is_running());
    }

    #[test]
    fn agent_launch_context_injects_unified_scope_and_suspends_token_on_private_tabs() {
        let normal = AgentLaunchContext {
            socket_path: PathBuf::from("/run/user/1000/omasium/broker.sock"),
            session_token: Some("tok_secret".into()),
            tab_id: "tab_01ABC".into(),
            workspace: "shell".into(),
            project_dir: PathBuf::from("/home/user/Projects/omarchy-shell"),
            is_private: false,
        };
        let env_map: std::collections::BTreeMap<_, _> = normal.env_pairs().into_iter().collect();
        assert_eq!(
            env_map.get("OMASIUM_SOCKET").map(String::as_str),
            Some("/run/user/1000/omasium/broker.sock")
        );
        assert_eq!(
            env_map.get("OMASIUM_TAB_ID").map(String::as_str),
            Some("tab_01ABC")
        );
        assert_eq!(
            env_map.get("OMASIUM_WORKSPACE").map(String::as_str),
            Some("shell")
        );
        assert_eq!(
            env_map.get("OMASIUM_PROJECT_DIR").map(String::as_str),
            Some("/home/user/Projects/omarchy-shell")
        );
        assert_eq!(
            env_map.get("OMASIUM_SESSION_TOKEN").map(String::as_str),
            Some("tok_secret")
        );

        let private = AgentLaunchContext {
            is_private: true,
            ..normal
        };
        let priv_map: std::collections::BTreeMap<_, _> = private.env_pairs().into_iter().collect();
        assert!(!priv_map.contains_key("OMASIUM_SESSION_TOKEN"));
    }

    #[test]
    fn terminal_buffer_strips_ansi_sequences_and_handles_carriage_return_and_clear() {
        let mut buf = TerminalBuffer::new();
        buf.push_bytes(b"\x1b[32mclaude\x1b[0m > hello\r\nsecond line");
        assert_eq!(buf.lines(), &["claude > hello", "second line"]);

        // Carriage return overwrites current line cleanly.
        buf.push_bytes(b"\rprogress 50%");
        assert_eq!(buf.lines().last().unwrap(), "progress 50%");

        // Clear screen (`ESC[2J` + `ESC[H`).
        buf.push_bytes(b"\x1b[2J\x1b[Hfresh");
        assert_eq!(buf.lines(), vec!["fresh"]);
    }

    #[test]
    fn read_default_agent_file_handles_missing_empty_and_configured_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent");
        assert_eq!(read_default_agent_file(&path), None);

        fs::write(&path, "   \n").unwrap();
        assert_eq!(read_default_agent_file(&path), None);

        fs::write(&path, "claude\n").unwrap();
        assert_eq!(read_default_agent_file(&path), Some("claude".to_owned()));
    }

    #[test]
    fn terminal_buffer_parses_ansi_sgr_colors_attributes_and_cursor_position() {
        let mut buf = TerminalBuffer::new();
        buf.push_bytes(b"\x1b[1;32mclaude\x1b[0m \x1b[91merr\x1b[0m");
        assert_eq!(buf.lines(), &["claude err"]);
        assert_eq!(buf.cursor_position(), (0, 10));

        let styled = buf.styled_lines();
        assert_eq!(styled.len(), 1);
        assert_eq!(styled[0].spans.len(), 2);
        assert_eq!(&styled[0].text[styled[0].spans[0].0.clone()], "claude");
        assert!(styled[0].spans[0].1.bold);
        assert_eq!(styled[0].spans[0].1.fg, Some(AnsiColor::Indexed(2)));
        assert_eq!(&styled[0].text[styled[0].spans[1].0.clone()], "err");
        assert_eq!(styled[0].spans[1].1.fg, Some(AnsiColor::Indexed(9)));

        // Split-chunk CSI SGR sequence should parse cleanly across reads.
        buf.push_bytes(b"\r\n\x1b[38;2;10;");
        buf.push_bytes(b"20;30mhi\x1b[0m");
        let styled2 = buf.styled_lines();
        assert_eq!(styled2[1].text, "hi");
        assert_eq!(styled2[1].spans[0].1.fg, Some(AnsiColor::Rgb(0x0a141e)));
        assert_eq!(buf.cursor_position(), (1, 2));
    }
}

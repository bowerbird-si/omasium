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
    AnyElement, Context, FocusHandle, FontStyle, FontWeight, HighlightStyle, Hsla, KeyDownEvent,
    Role, StyledText, UnderlineStyle, div, prelude::*, px, rgb,
};
use omasium_config::AgentConfig;
use omasium_notes::expand_notes_dir;

use crate::{Shell, Theme};

use super::icons::{Icon, icon_svg, keybind_tooltip};

const MAX_SCROLLBACK_LINES: usize = 400;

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

/// ANSI color value parsed from SGR escape sequences (`\x1b[...m`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnsiColor {
    /// Standard 16-color palette (`0..16` mapped to `theme.ansi`) or xterm 256-color index.
    Indexed(u8),
    /// 24-bit truecolor (`0xRRGGBB`).
    Rgb(u32),
}

/// Per-cell text attributes parsed from ANSI SGR escape sequences.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnsiCellStyle {
    pub fg: Option<AnsiColor>,
    pub bg: Option<AnsiColor>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
}

impl AnsiCellStyle {
    fn is_plain(self) -> bool {
        self == Self::default()
    }

    fn apply_sgr_params(&mut self, params: &str) {
        let nums: Vec<u16> = if params.trim().is_empty() {
            vec![0]
        } else {
            params
                .split(';')
                .map(|part| part.trim().parse::<u16>().unwrap_or(0))
                .collect()
        };
        let mut i = 0;
        while i < nums.len() {
            match nums[i] {
                0 => *self = Self::default(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = true,
                7 => self.inverse = true,
                22 => {
                    self.bold = false;
                    self.dim = false;
                }
                23 => self.italic = false,
                24 => self.underline = false,
                27 => self.inverse = false,
                30..=37 => self.fg = Some(AnsiColor::Indexed((nums[i] - 30) as u8)),
                38 => {
                    if let Some((color, consumed)) = parse_extended_sgr_color(&nums[i + 1..]) {
                        self.fg = Some(color);
                        i += consumed;
                    }
                }
                39 => self.fg = None,
                40..=47 => self.bg = Some(AnsiColor::Indexed((nums[i] - 40) as u8)),
                48 => {
                    if let Some((color, consumed)) = parse_extended_sgr_color(&nums[i + 1..]) {
                        self.bg = Some(color);
                        i += consumed;
                    }
                }
                49 => self.bg = None,
                90..=97 => self.fg = Some(AnsiColor::Indexed((nums[i] - 90 + 8) as u8)),
                100..=107 => self.bg = Some(AnsiColor::Indexed((nums[i] - 100 + 8) as u8)),
                _ => {}
            }
            i += 1;
        }
    }
}

fn parse_extended_sgr_color(rest: &[u16]) -> Option<(AnsiColor, usize)> {
    match rest.first().copied()? {
        5 => {
            let idx = (*rest.get(1)?).min(255) as u8;
            Some((AnsiColor::Indexed(idx), 2))
        }
        2 => {
            let r = (*rest.get(1)?).min(255) as u32;
            let g = (*rest.get(2)?).min(255) as u32;
            let b = (*rest.get(3)?).min(255) as u32;
            Some((AnsiColor::Rgb((r << 16) | (g << 8) | b), 4))
        }
        _ => None,
    }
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

/// Snapshot of a single rendered terminal row with coalesced byte-range SGR spans.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyledTerminalLine {
    pub text: String,
    pub spans: Vec<(Range<usize>, AnsiCellStyle)>,
}

/// Minimal ANSI/VT100 line buffer backing the embedded GPUI coding-agent terminal.
#[derive(Clone, Debug, Default)]
pub struct TerminalBuffer {
    lines: Vec<String>,
    line_styles: Vec<Vec<AnsiCellStyle>>,
    cursor_col: usize,
    parser: AnsiState,
    csi_buf: String,
    current_style: AnsiCellStyle,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum AnsiState {
    #[default]
    Normal,
    Esc,
    Csi,
    Osc,
    OscEsc,
}

impl TerminalBuffer {
    #[must_use]
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            line_styles: vec![Vec::new()],
            cursor_col: 0,
            parser: AnsiState::Normal,
            csi_buf: String::new(),
            current_style: AnsiCellStyle::default(),
        }
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.lines.push(String::new());
        self.line_styles.clear();
        self.line_styles.push(Vec::new());
        self.cursor_col = 0;
        self.parser = AnsiState::Normal;
        self.csi_buf.clear();
    }

    /// Feed raw UTF-8/byte stream chunks from the PTY master fd, parsing ANSI SGR
    /// color/attribute sequences while handling `\r`, `\n`, `\x08`, and screen clears.
    pub fn push_bytes(&mut self, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes);
        if self.lines.is_empty() {
            self.lines.push(String::new());
            self.line_styles.push(Vec::new());
        }
        for ch in text.chars() {
            match self.parser {
                AnsiState::Normal => match ch {
                    '\x1b' => self.parser = AnsiState::Esc,
                    '\n' => {
                        self.lines.push(String::new());
                        self.line_styles.push(Vec::new());
                        self.cursor_col = 0;
                        if self.lines.len() > MAX_SCROLLBACK_LINES {
                            let excess = self.lines.len() - MAX_SCROLLBACK_LINES;
                            self.lines.drain(0..excess);
                            self.line_styles.drain(0..excess);
                        }
                    }
                    '\r' => {
                        self.cursor_col = 0;
                    }
                    '\x08' => {
                        if self.cursor_col > 0 {
                            self.cursor_col -= 1;
                            if let Some(last) = self.lines.last_mut() {
                                truncate_to_char_col(last, self.cursor_col);
                            }
                            if let Some(styles) = self.line_styles.last_mut() {
                                styles.truncate(self.cursor_col);
                            }
                        }
                    }
                    '\t' => {
                        let spaces = 4 - (self.cursor_col % 4);
                        for _ in 0..spaces {
                            self.write_char(' ');
                        }
                    }
                    c if !c.is_control() => self.write_char(c),
                    _ => {}
                },
                AnsiState::Esc => match ch {
                    '[' => {
                        self.csi_buf.clear();
                        self.parser = AnsiState::Csi;
                    }
                    ']' => self.parser = AnsiState::Osc,
                    _ => self.parser = AnsiState::Normal,
                },
                AnsiState::Csi => {
                    if ('@'..='~').contains(&ch) {
                        match ch {
                            'm' => self.current_style.apply_sgr_params(&self.csi_buf),
                            'J' if self.csi_buf == "2" || self.csi_buf == "3" => {
                                self.clear();
                            }
                            'K' => {
                                if let Some(last) = self.lines.last_mut() {
                                    truncate_to_char_col(last, self.cursor_col);
                                }
                                if let Some(styles) = self.line_styles.last_mut() {
                                    styles.truncate(self.cursor_col);
                                }
                            }
                            'G' => {
                                let col_1 = self.csi_buf.trim().parse::<usize>().unwrap_or(1);
                                self.cursor_col = col_1.saturating_sub(1);
                            }
                            _ => {}
                        }
                        self.csi_buf.clear();
                        self.parser = AnsiState::Normal;
                    } else {
                        self.csi_buf.push(ch);
                    }
                }
                AnsiState::Osc => match ch {
                    '\x07' => self.parser = AnsiState::Normal,
                    '\x1b' => self.parser = AnsiState::OscEsc,
                    _ => {}
                },
                AnsiState::OscEsc => {
                    self.parser = AnsiState::Normal;
                }
            }
        }
    }

    fn write_char(&mut self, ch: char) {
        if self.lines.is_empty() {
            self.lines.push(String::new());
            self.line_styles.push(Vec::new());
        }
        let line = self.lines.last_mut().expect("non-empty");
        let styles = self.line_styles.last_mut().expect("non-empty");
        let char_count = line.chars().count();
        if self.cursor_col > char_count {
            let pad = self.cursor_col - char_count;
            for _ in 0..pad {
                line.push(' ');
                styles.push(AnsiCellStyle::default());
            }
        }
        if self.cursor_col >= line.chars().count() {
            line.push(ch);
            styles.push(self.current_style);
        } else {
            let mut chars: Vec<char> = line.chars().collect();
            chars[self.cursor_col] = ch;
            *line = chars.into_iter().collect();
            if self.cursor_col < styles.len() {
                styles[self.cursor_col] = self.current_style;
            } else {
                styles.push(self.current_style);
            }
        }
        self.cursor_col += 1;
    }

    #[must_use]
    #[allow(dead_code)]
    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    /// Active `(line_index, column)` cursor coordinates inside the scrollback buffer.
    #[must_use]
    pub fn cursor_position(&self) -> (usize, usize) {
        (self.lines.len().saturating_sub(1), self.cursor_col)
    }

    /// Snapshot all lines with coalesced byte-range SGR style spans.
    #[must_use]
    pub fn styled_lines(&self) -> Vec<StyledTerminalLine> {
        self.lines
            .iter()
            .enumerate()
            .map(|(line_idx, text)| {
                let styles = self
                    .line_styles
                    .get(line_idx)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let mut spans: Vec<(Range<usize>, AnsiCellStyle)> = Vec::new();
                for (char_idx, (byte_start, ch)) in text.char_indices().enumerate() {
                    let style = styles.get(char_idx).copied().unwrap_or_default();
                    if style.is_plain() {
                        continue;
                    }
                    let byte_end = byte_start + ch.len_utf8();
                    if let Some((prev_range, prev_style)) = spans.last_mut()
                        && *prev_style == style
                        && prev_range.end == byte_start
                    {
                        prev_range.end = byte_end;
                    } else {
                        spans.push((byte_start..byte_end, style));
                    }
                }
                StyledTerminalLine {
                    text: text.clone(),
                    spans,
                }
            })
            .collect()
    }
}

fn truncate_to_char_col(s: &mut String, col: usize) {
    if let Some((byte_idx, _)) = s.char_indices().nth(col) {
        s.truncate(byte_idx);
    }
}

/// Convert a GPUI `KeyDownEvent` into raw VT100 terminal bytes for the PTY master.
#[must_use]
pub fn key_event_to_pty_bytes(event: &KeyDownEvent) -> Option<Vec<u8>> {
    let ks = &event.keystroke;
    if ks.modifiers.alt || ks.modifiers.platform {
        return None;
    }
    if ks.modifiers.control && !ks.modifiers.shift {
        let key = ks.key.to_ascii_lowercase();
        if key.len() == 1 {
            let b = key.as_bytes()[0];
            if b.is_ascii_lowercase() {
                return Some(vec![b - b'a' + 1]);
            }
        }
        return None;
    }
    match ks.key.as_str() {
        "enter" => Some(b"\r".to_vec()),
        "backspace" => Some(vec![0x7f]),
        "tab" => Some(b"\t".to_vec()),
        "up" => Some(b"\x1b[A".to_vec()),
        "down" => Some(b"\x1b[B".to_vec()),
        "right" => Some(b"\x1b[C".to_vec()),
        "left" => Some(b"\x1b[D".to_vec()),
        "home" => Some(b"\x1b[H".to_vec()),
        "end" => Some(b"\x1b[F".to_vec()),
        "delete" => Some(b"\x1b[3~".to_vec()),
        _ => ks
            .key_char
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| s.as_bytes().to_vec()),
    }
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
        buffer: Arc<Mutex<TerminalBuffer>>,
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
        thread::Builder::new()
            .name("omasium-agent-pty".into())
            .spawn(move || {
                let mut reader = std::fs::File::from(reader_fd);
                let mut chunk = [0u8; 4096];
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            if let Ok(mut guard) = buffer.lock() {
                                guard.push_bytes(&chunk[..n]);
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

    fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(20);
        let rows = rows.max(6);
        if self.cols == cols && self.rows == rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: valid PTY master fd and initialized `winsize`.
        unsafe {
            let _ = libc::ioctl(self.master_fd.as_raw_fd(), libc::TIOCSWINSZ, &ws);
        }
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
    buffer: Arc<Mutex<TerminalBuffer>>,
    last_context: Option<AgentLaunchContext>,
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
            buffer: Arc::new(Mutex::new(TerminalBuffer::new())),
            last_context: None,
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
                                shell.poll_agent_status();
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

    pub fn resize_for_pixels(&mut self, width_px: f32, height_px: f32, font_size: f32) {
        if let Some(pty) = &mut self.pty {
            let cell_font = (font_size - 0.5).max(11.0).round();
            let char_w = (cell_font * 0.62).max(6.0);
            let line_h = (cell_font * 1.35).round().max(16.0);
            let cols = ((width_px - 20.0).max(120.0) / char_w).floor() as u16;
            let rows = ((height_px - 80.0).max(120.0) / line_h).floor() as u16;
            pty.resize(cols, rows);
        }
    }

    pub fn shutdown(&mut self) {
        self._wake_task = None;
        self.pty = None;
        self.status = AgentStatus::Idle;
    }

    #[must_use]
    #[allow(dead_code)]
    pub fn visible_lines(&self) -> Vec<String> {
        self.buffer
            .lock()
            .map(|b| b.lines().to_vec())
            .unwrap_or_default()
    }

    #[must_use]
    fn visible_styled_snapshot(&self) -> (Vec<StyledTerminalLine>, (usize, usize)) {
        self.buffer
            .lock()
            .map(|b| (b.styled_lines(), b.cursor_position()))
            .unwrap_or_else(|_| (Vec::new(), (0, 0)))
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
    hl
}

fn render_styled_terminal_line(
    line: StyledTerminalLine,
    cursor_col: Option<usize>,
    theme: &Theme,
) -> AnyElement {
    let mut text = line.text;
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = line
        .spans
        .into_iter()
        .map(|(range, style)| (range, ansi_style_to_highlight(style, theme)))
        .collect();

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
            // Split any existing highlight overlapping the cursor cell so ranges stay disjoint & sorted.
            let mut updated = Vec::with_capacity(highlights.len() + 2);
            let mut inserted = false;
            for (r, st) in highlights {
                if r.end <= byte_start {
                    updated.push((r, st));
                } else if r.start >= byte_end {
                    if !inserted {
                        updated.push((byte_start..byte_end, cursor_style));
                        inserted = true;
                    }
                    updated.push((r, st));
                } else {
                    if r.start < byte_start {
                        updated.push((r.start..byte_start, st));
                    }
                    if !inserted {
                        updated.push((byte_start..byte_end, cursor_style));
                        inserted = true;
                    }
                    if r.end > byte_end {
                        updated.push((byte_end..r.end, st));
                    }
                }
            }
            if !inserted {
                updated.push((byte_start..byte_end, cursor_style));
            }
            highlights = updated;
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
            let dir_display = abbreviate_home_path(project_dir);
            let subheader_label = match exited_code {
                Some(code) => format!("{agent_name} · exited ({code}) · {dir_display}"),
                None => format!("{agent_name} · {dir_display}"),
            };
            let (styled_lines, (cursor_row, cursor_col)) = agent.visible_styled_snapshot();
            let show_cursor = exited_code.is_none();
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
                        .overflow_y_scroll()
                        .p(px(10.))
                        .bg(rgb(theme.background))
                        .font_family(theme.font_mono.clone())
                        .text_size(px(cell_font))
                        .line_height(px(cell_lh))
                        .text_color(rgb(theme.foreground))
                        .flex()
                        .flex_col()
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                this.focus_agent_terminal(window, cx);
                            }),
                        )
                        .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                            if let Some(bytes) = key_event_to_pty_bytes(event) {
                                this.write_agent_input(&bytes);
                                cx.stop_propagation();
                            }
                        }))
                        .children(styled_lines.into_iter().enumerate().map(|(idx, line)| {
                            let active_col =
                                (show_cursor && idx == cursor_row).then_some(cursor_col);
                            div()
                                .id(("pty-line", idx))
                                .flex_none()
                                .min_h(px(cell_lh))
                                .child(render_styled_terminal_line(line, active_col, theme))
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

        // Clear screen (`ESC[2J`).
        buf.push_bytes(b"\x1b[2Jfresh");
        assert_eq!(buf.lines(), &["fresh"]);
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
        buf.push_bytes(b"\n\x1b[38;2;10;");
        buf.push_bytes(b"20;30mhi\x1b[0m");
        let styled2 = buf.styled_lines();
        assert_eq!(styled2[1].text, "hi");
        assert_eq!(styled2[1].spans[0].1.fg, Some(AnsiColor::Rgb(0x0a141e)));
        assert_eq!(buf.cursor_position(), (1, 2));
    }
}

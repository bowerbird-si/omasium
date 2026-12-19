//! Live CEF 158 Downloads (`CefDownloadHandler`) & Audio/Media Mute Backend
//! (`BWB-1502`, `docs/downloads-media.md`).
//!
//! - Routes all downloads into the configured download directory without native
//!   blocking dialogs or auto-executing downloaded binaries/scripts.
//! - Emits typed `DownloadStarted` / `DownloadProgress` / `DownloadCompleted` /
//!   `DownloadCancelled` events over `host_protocol`.
//! - Supports live `PauseDownload` / `ResumeDownload` / `CancelDownload` via
//!   retained `CefDownloadItemCallback` handles, removing partial `.crdownload`
//!   files cleanly on mid-transfer cancellation.
//! - Respects per-view `is_private` state: Private downloads save to disk as
//!   requested, NEVER write `user.xdg.origin.url` extended attributes, and emit
//!   `is_private = true` so `ShellController` excludes them from SQLite history.
//! - Wires `SetTabMuted` -> `CefBrowserHost::set_audio_muted` and tracks real-time
//!   audible playback + `DisplayHandler::on_media_access_change` -> `AudioStateChanged`
//!   without capturing/muting OS audio playback.

use std::collections::{HashMap, HashSet};
use std::env;
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI32, Ordering},
};
use std::time::{Duration, Instant};

use cef::*;
use omasium_shield::strip_tracking_params;

use super::host_protocol::{DOWNLOADS_DIR_ENV, DOWNLOADS_ORIGIN_XATTR_ENV, HelperExtensionEvent};

/// Minimum interval between routine `DownloadProgress` emissions (pause/resume
/// transitions and percentage changes still emit immediately).
const PROGRESS_THROTTLE: Duration = Duration::from_millis(50);

/// Linux XDG provenance extended attribute written on ordinary completed downloads.
#[cfg(target_os = "linux")]
const XDG_ORIGIN_URL_XATTR: &str = "user.xdg.origin.url";

/// Passive DOM/WebAudio observer script injected once per view via CDP
/// `Page.addScriptToEvaluateOnNewDocument` paired with `Runtime.addBinding`.
/// Reports audible playback transitions without interfering with OS audio output.
const AUDIO_OBSERVER_JS: &str = r#"(function(){
"use strict";
if (window.__omasiumAudioHookInstalled) { return; }
window.__omasiumAudioHookInstalled = true;
const activeContexts = new Set();
let lastAudible = null;
const isMediaElementAudible = (el) => {
  try {
    return !el.paused && !el.ended && !el.muted && (typeof el.volume !== "number" || el.volume > 0);
  } catch (_) {
    return false;
  }
};
const computeAudible = () => {
  try {
    const media = document.querySelectorAll ? document.querySelectorAll("audio,video") : [];
    for (let i = 0; i < media.length; i++) {
      if (isMediaElementAudible(media[i])) { return true; }
    }
  } catch (_) {}
  for (const ctx of activeContexts) {
    try {
      if (ctx && ctx.state === "running") { return true; }
    } catch (_) {}
  }
  return false;
};
const report = () => {
  const audible = computeAudible();
  if (audible === lastAudible) { return; }
  lastAudible = audible;
  try {
    if (typeof window.__omasiumAudioState === "function") {
      window.__omasiumAudioState(audible ? "1" : "0");
    }
  } catch (_) {}
};
const events = ["play", "playing", "pause", "ended", "emptied", "volumechange", "abort", "stalled"];
for (const ev of events) {
  document.addEventListener(ev, report, true);
}
// Only report normalized error classes and two feature bits, never the media URL.
let lastError = -Infinity;
document.addEventListener("error", event => {
  const el = event.target;
  if (!(el instanceof HTMLMediaElement) || !el.error || performance.now() - lastError < 5000) return;
  lastError = performance.now();
  try {
    const supports = type => Number(!!window.MediaSource?.isTypeSupported(type));
    const avc = supports('video/mp4; codecs="avc1.42E01E"');
    const aac = supports('audio/mp4; codecs="mp4a.40.2"');
    window.__omasiumAudioState("media:" + el.error.code + avc + aac);
  } catch (_) {}
}, true);
const OrigAudioContext = window.AudioContext || window.webkitAudioContext;
if (typeof OrigAudioContext === "function") {
  const wrapCtx = (ctx) => {
    try {
      activeContexts.add(ctx);
      ctx.addEventListener("statechange", () => {
        if (ctx.state === "closed") { activeContexts.delete(ctx); }
        report();
      });
      report();
    } catch (_) {}
    return ctx;
  };
  const WrappedAudioContext = function(...args) {
    return wrapCtx(new OrigAudioContext(...args));
  };
  WrappedAudioContext.prototype = OrigAudioContext.prototype;
  Object.setPrototypeOf(WrappedAudioContext, OrigAudioContext);
  if (window.AudioContext) { window.AudioContext = WrappedAudioContext; }
  if (window.webkitAudioContext) { window.webkitAudioContext = WrappedAudioContext; }
}
})();"#;

/// Event callback forwarding download & audio events onto `omasium-cef`'s IPC socket.
pub type MediaDownloadEmitter = Arc<dyn Fn(HelperExtensionEvent) + Send + Sync>;

#[derive(Clone, Debug)]
struct DownloadConfig {
    download_dir: PathBuf,
    write_origin_xattr: bool,
    ask_where: bool,
}

impl DownloadConfig {
    fn from_env() -> Self {
        let download_dir = env::var_os(DOWNLOADS_DIR_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join("Downloads")))
            .unwrap_or_else(|| env::temp_dir().join("omasium-downloads"));

        let write_origin_xattr = env::var(DOWNLOADS_ORIGIN_XATTR_ENV)
            .ok()
            .map(|v| {
                let lower = v.trim().to_ascii_lowercase();
                !matches!(lower.as_str(), "0" | "false" | "no" | "off")
            })
            .unwrap_or(true);

        Self {
            download_dir,
            write_origin_xattr,
            ask_where: false,
        }
    }
}

struct ActiveDownload {
    view_id: u64,
    url: String,
    original_url: String,
    requested_path: PathBuf,
    full_path: PathBuf,
    mime_type: String,
    is_private: bool,
    pending_path: Option<(BeforeDownloadCallback, i64)>,
    callback: Option<DownloadItemCallback>,
    last_progress_emit: Option<Instant>,
    last_percent: i32,
    last_paused: bool,
    pause_requested: bool,
    resume_requested: bool,
    cancel_requested: bool,
    completed_emitted: bool,
    cancelled_emitted: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AudioTrackerState {
    document: u64,
    audible: bool,
    muted: bool,
    has_video_access: bool,
    has_audio_access: bool,
}

/// Shared Downloads & Audio/Media coordinator owned by `MultiTabContext`.
pub struct DownloadMediaRuntime {
    emit: MediaDownloadEmitter,
    config: Mutex<DownloadConfig>,
    view_privacy: Mutex<HashMap<u64, bool>>,
    downloads: Mutex<HashMap<u32, ActiveDownload>>,
    audio: Mutex<HashMap<u64, AudioTrackerState>>,
    next_cdp_id: AtomicI32,
}

impl DownloadMediaRuntime {
    pub fn from_env(emit: MediaDownloadEmitter) -> Arc<Self> {
        Arc::new(Self {
            emit,
            config: Mutex::new(DownloadConfig::from_env()),
            view_privacy: Mutex::new(HashMap::new()),
            downloads: Mutex::new(HashMap::new()),
            audio: Mutex::new(HashMap::new()),
            next_cdp_id: AtomicI32::new(200_000),
        })
    }

    /// Create a per-view `CefDownloadHandler` tied to `view_id`.
    pub fn download_handler(self: &Arc<Self>, view_id: u64) -> DownloadHandler {
        OmasiumDownloadHandler::new(Arc::clone(self), view_id)
    }

    /// Attach a per-view passive audio playback CDP observer (`Runtime.bindingCalled`).
    pub fn attach_media_observer(
        self: &Arc<Self>,
        view_id: u64,
        host: &BrowserHost,
    ) -> Option<Registration> {
        self.audio.lock().unwrap().entry(view_id).or_default();
        let mut observer = MediaCdpObserver::new(Arc::clone(self), view_id);
        let reg = host.add_dev_tools_message_observer(Some(&mut observer));
        self.send_cdp(host, "Runtime.enable", serde_json::json!({}));
        self.send_cdp(
            host,
            "Runtime.addBinding",
            serde_json::json!({ "name": "__omasiumAudioState" }),
        );
        self.send_cdp(host, "Page.enable", serde_json::json!({}));
        self.send_cdp(
            host,
            "Page.addScriptToEvaluateOnNewDocument",
            serde_json::json!({ "source": AUDIO_OBSERVER_JS }),
        );
        reg
    }

    /// Clean up view state when a browser closes.
    pub fn unregister_view(&self, view_id: u64) {
        let pending: Vec<_> = self
            .downloads
            .lock()
            .unwrap()
            .iter_mut()
            .filter(|(_, d)| d.view_id == view_id)
            .filter_map(|(_, d)| d.pending_path.take())
            .collect();
        drop(pending);
        self.view_privacy.lock().unwrap().remove(&view_id);
        let was_audible = self
            .audio
            .lock()
            .unwrap()
            .remove(&view_id)
            .is_some_and(|st| st.audible || st.has_audio_access || st.has_video_access);
        if was_audible {
            (self.emit)(HelperExtensionEvent::AudioStateChanged {
                view_id,
                audible: false,
                muted: false,
                has_video_access: false,
                has_audio_access: false,
            });
        }
    }

    /// Reset audible playback state when a main-frame document navigates away.
    pub fn on_document_committed(&self, view_id: u64, document: u64) {
        let changed = {
            let mut map = self.audio.lock().unwrap();
            let entry = map.entry(view_id).or_default();
            entry.document = document;
            if entry.audible {
                entry.audible = false;
                Some(*entry)
            } else {
                None
            }
        };
        if let Some(st) = changed {
            self.emit_audio_state(view_id, st);
        }
    }

    /// Reconfigure download directory and xattr provenance policy live.
    pub fn configure_downloads(
        &self,
        download_dir: &str,
        write_origin_xattr: bool,
        ask_where: bool,
    ) {
        let mut cfg = self.config.lock().unwrap();
        if !download_dir.trim().is_empty() {
            cfg.download_dir = PathBuf::from(download_dir.trim());
        }
        cfg.write_origin_xattr = write_origin_xattr;
        cfg.ask_where = ask_where;
    }

    /// Mark whether `view_id` belongs to a Private window.
    pub fn set_view_private(&self, view_id: u64, is_private: bool) {
        self.view_privacy
            .lock()
            .unwrap()
            .insert(view_id, is_private);
    }

    pub fn is_view_private(&self, view_id: u64) -> bool {
        self.view_privacy
            .lock()
            .unwrap()
            .get(&view_id)
            .copied()
            .unwrap_or(false)
    }

    /// Live command: `PauseDownload { download_id }`.
    pub fn pause_download(&self, download_id: u32) {
        let cb = {
            let mut map = self.downloads.lock().unwrap();
            let Some(entry) = map.get_mut(&download_id) else {
                return;
            };
            entry.pause_requested = true;
            entry.resume_requested = false;
            entry.callback.clone()
        };
        if let Some(cb) = cb {
            cb.pause();
        }
    }

    /// Live command: `ResumeDownload { download_id }`.
    pub fn resume_download(&self, download_id: u32) {
        let cb = {
            let mut map = self.downloads.lock().unwrap();
            let Some(entry) = map.get_mut(&download_id) else {
                return;
            };
            entry.resume_requested = true;
            entry.pause_requested = false;
            entry.callback.clone()
        };
        if let Some(cb) = cb {
            cb.resume();
        }
    }

    /// Live command: `CancelDownload { download_id }`.
    pub fn cancel_download(&self, download_id: u32) {
        let cb = {
            let mut map = self.downloads.lock().unwrap();
            let Some(entry) = map.get_mut(&download_id) else {
                return;
            };
            entry.cancel_requested = true;
            entry.pause_requested = false;
            entry.resume_requested = false;
            entry.callback.clone()
        };
        if let Some(cb) = cb {
            cb.cancel();
        }
    }

    /// Live command: `SetTabMuted { view_id, muted }` -> `CefBrowserHost::set_audio_muted`.
    pub fn set_tab_muted(&self, view_id: u64, host: &BrowserHost, muted: bool) {
        host.set_audio_muted(i32::from(muted));
        let actual_muted = host.is_audio_muted() != 0;
        let state = {
            let mut map = self.audio.lock().unwrap();
            let entry = map.entry(view_id).or_default();
            entry.muted = actual_muted;
            *entry
        };
        self.emit_audio_state(view_id, state);
    }

    /// Hook for `DisplayHandler::on_media_access_change`.
    pub fn on_media_access_change(
        &self,
        view_id: u64,
        has_video_access: bool,
        has_audio_access: bool,
    ) {
        let changed = {
            let mut map = self.audio.lock().unwrap();
            let entry = map.entry(view_id).or_default();
            if entry.has_video_access != has_video_access
                || entry.has_audio_access != has_audio_access
            {
                entry.has_video_access = has_video_access;
                entry.has_audio_access = has_audio_access;
                Some(*entry)
            } else {
                None
            }
        };
        if let Some(st) = changed {
            self.emit_audio_state(view_id, st);
        }
    }

    /// Hook called by `MediaCdpObserver` when HTML5 `<audio>`/`<video>` or WebAudio starts/stops.
    fn on_audible_playback_changed(&self, view_id: u64, audible: bool) {
        let changed = {
            let mut map = self.audio.lock().unwrap();
            let entry = map.entry(view_id).or_default();
            if entry.audible != audible {
                entry.audible = audible;
                Some(*entry)
            } else {
                None
            }
        };
        if let Some(st) = changed {
            self.emit_audio_state(view_id, st);
        }
    }

    fn emit_audio_state(&self, view_id: u64, state: AudioTrackerState) {
        (self.emit)(HelperExtensionEvent::AudioStateChanged {
            view_id,
            audible: state.audible,
            muted: state.muted,
            has_video_access: state.has_video_access,
            has_audio_access: state.has_audio_access,
        });
    }

    fn send_cdp(&self, host: &BrowserHost, method: &str, params: serde_json::Value) {
        let id = self.next_cdp_id.fetch_add(1, Ordering::Relaxed);
        let payload = serde_json::json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Ok(bytes) = serde_json::to_vec(&payload) {
            let _ = host.send_dev_tools_message(Some(&bytes));
        }
    }

    fn handle_before_download(
        &self,
        view_id: u64,
        download_item: &DownloadItem,
        suggested_name: &str,
        callback: &BeforeDownloadCallback,
    ) -> i32 {
        let download_id = download_item.id();
        let url = CefString::from(&download_item.url()).to_string();
        let original_url = CefString::from(&download_item.original_url()).to_string();
        let mime_type = CefString::from(&download_item.mime_type()).to_string();
        let total_bytes = download_item.total_bytes();
        let is_private = self.is_view_private(view_id);

        let download_dir = self.config.lock().unwrap().download_dir.clone();
        let _ = fs::create_dir_all(&download_dir);

        let target_path = {
            let active = self.downloads.lock().unwrap();
            let active_paths: HashSet<PathBuf> = active
                .values()
                .filter(|d| !d.completed_emitted && !d.cancelled_emitted)
                .map(|d| d.requested_path.clone())
                .collect();
            resolve_unique_download_path(&download_dir, suggested_name, &active_paths)
        };

        let sanitized_name = target_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download")
            .to_owned();
        let ask = self.config.lock().unwrap().ask_where;
        let full_path_str = target_path.to_string_lossy().into_owned();

        self.downloads.lock().unwrap().insert(
            download_id,
            ActiveDownload {
                view_id,
                url: url.clone(),
                original_url: original_url.clone(),
                requested_path: target_path.clone(),
                full_path: target_path,
                mime_type: mime_type.clone(),
                is_private,
                pending_path: Some((callback.clone(), total_bytes)),
                callback: None,
                last_progress_emit: None,
                last_percent: -1,
                last_paused: false,
                pause_requested: false,
                resume_requested: false,
                cancel_requested: false,
                completed_emitted: false,
                cancelled_emitted: false,
            },
        );

        if ask {
            (self.emit)(HelperExtensionEvent::ChooseDownloadPath {
                view_id,
                download_id,
                suggested_name: sanitized_name,
            });
        } else {
            self.resolve_path(view_id, download_id, Some(&full_path_str));
        }
        1
    }

    /// Called only on CEF's UI thread. Dropping an uncontinued callback
    /// cancels the download. Never invoke CEF under the downloads mutex.
    pub fn resolve_path(&self, view_id: u64, download_id: u32, path: Option<&str>) {
        let mut map = self.downloads.lock().unwrap();
        let Some(entry) = map.get_mut(&download_id).filter(|e| e.view_id == view_id) else {
            return;
        };
        let Some((callback, total_bytes)) = entry.pending_path.take() else {
            return;
        };
        if entry.cancelled_emitted || entry.completed_emitted || entry.cancel_requested {
            drop(map);
            return;
        }
        let Some(path) = path
            .map(Path::new)
            .filter(|p| p.is_absolute() && p.file_name().is_some())
        else {
            // Some CEF builds drop a never-continued download without a
            // terminal callback. No file has been authorized or opened yet.
            entry.cancel_requested = true;
            entry.cancelled_emitted = true;
            let is_private = entry.is_private;
            drop(map);
            drop(callback);
            (self.emit)(HelperExtensionEvent::DownloadCancelled {
                view_id,
                download_id,
                full_path: String::new(),
                interrupted: false,
                partial_removed: false,
                is_private,
            });
            return;
        };
        let active = map
            .iter()
            .filter(|(id, d)| **id != download_id && !d.completed_emitted && !d.cancelled_emitted)
            .map(|(_, d)| d.requested_path.clone())
            .collect();
        let target = resolve_unique_download_path(
            path.parent().unwrap(),
            path.file_name().unwrap().to_str().unwrap(),
            &active,
        );
        let full_path = target.to_string_lossy().into_owned();
        let entry = map.get_mut(&download_id).unwrap();
        entry.requested_path = target.clone();
        entry.full_path = target;
        let event = HelperExtensionEvent::DownloadStarted {
            view_id,
            download_id,
            url: entry.url.clone(),
            original_url: entry.original_url.clone(),
            total_bytes,
            suggested_name: entry
                .full_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            full_path: full_path.clone(),
            mime_type: entry.mime_type.clone(),
            is_private: entry.is_private,
        };
        drop(map);
        (self.emit)(event);
        callback.cont(Some(&full_path.as_str().into()), 0);
    }

    fn handle_download_updated(
        &self,
        view_id: u64,
        download_item: &DownloadItem,
        callback: Option<&mut DownloadItemCallback>,
    ) {
        let download_id = download_item.id();
        let is_complete = download_item.is_complete() != 0;
        let is_canceled = download_item.is_canceled() != 0;
        let is_interrupted = download_item.is_interrupted() != 0;
        let is_in_progress = download_item.is_in_progress() != 0;
        let is_paused = download_item.is_paused() != 0;
        let received_bytes = download_item.received_bytes();
        let total_bytes = download_item.total_bytes();
        let percent_complete = download_item.percent_complete();
        let current_speed = download_item.current_speed();
        let item_full_path = CefString::from(&download_item.full_path()).to_string();
        let item_url = CefString::from(&download_item.url()).to_string();
        let item_mime = CefString::from(&download_item.mime_type()).to_string();

        let write_origin_xattr = self.config.lock().unwrap().write_origin_xattr;

        enum Action {
            None,
            InvokeCancel(DownloadItemCallback),
            InvokePause(DownloadItemCallback),
            InvokeResume(DownloadItemCallback),
            EmitProgress(HelperExtensionEvent),
            FinalizeComplete {
                view_id: u64,
                url: String,
                origin_url: String,
                full_path: PathBuf,
                mime_type: String,
                is_private: bool,
            },
            FinalizeCancelled {
                view_id: u64,
                requested_path: PathBuf,
                full_path: PathBuf,
                interrupted: bool,
                is_private: bool,
            },
        }

        let action = {
            let mut map = self.downloads.lock().unwrap();
            let entry = map.entry(download_id).or_insert_with(|| {
                let fallback = PathBuf::from(&item_full_path);
                ActiveDownload {
                    view_id,
                    url: item_url.clone(),
                    original_url: CefString::from(&download_item.original_url()).to_string(),
                    requested_path: fallback.clone(),
                    full_path: fallback,
                    mime_type: item_mime.clone(),
                    is_private: self.is_view_private(view_id),
                    pending_path: None,
                    callback: None,
                    last_progress_emit: None,
                    last_percent: -1,
                    last_paused: false,
                    pause_requested: false,
                    resume_requested: false,
                    cancel_requested: false,
                    completed_emitted: false,
                    cancelled_emitted: false,
                }
            });

            if entry.cancelled_emitted || entry.completed_emitted {
                return;
            }
            if !item_full_path.is_empty() {
                entry.full_path = PathBuf::from(&item_full_path);
            }
            if !item_url.is_empty() {
                entry.url = item_url.clone();
            }
            if !item_mime.is_empty() {
                entry.mime_type = item_mime.clone();
            }
            if let Some(cb) = callback {
                entry.callback = Some(cb.clone());
            }

            if is_complete {
                if !entry.completed_emitted {
                    entry.completed_emitted = true;
                    entry.callback = None;
                    let origin_url = if !entry.original_url.is_empty() {
                        entry.original_url.clone()
                    } else {
                        entry.url.clone()
                    };
                    Action::FinalizeComplete {
                        view_id: entry.view_id,
                        url: entry.url.clone(),
                        origin_url,
                        full_path: entry.full_path.clone(),
                        mime_type: entry.mime_type.clone(),
                        is_private: entry.is_private,
                    }
                } else {
                    Action::None
                }
            } else if is_canceled || is_interrupted {
                if !entry.cancelled_emitted && !entry.completed_emitted {
                    entry.cancelled_emitted = true;
                    entry.callback = None;
                    Action::FinalizeCancelled {
                        view_id: entry.view_id,
                        requested_path: entry.requested_path.clone(),
                        full_path: entry.full_path.clone(),
                        interrupted: is_interrupted,
                        is_private: entry.is_private,
                    }
                } else {
                    Action::None
                }
            } else if is_in_progress {
                if entry.cancel_requested
                    && let Some(cb) = entry.callback.clone()
                {
                    Action::InvokeCancel(cb)
                } else if entry.pause_requested
                    && !is_paused
                    && let Some(cb) = entry.callback.clone()
                {
                    entry.pause_requested = false;
                    Action::InvokePause(cb)
                } else if entry.resume_requested
                    && is_paused
                    && let Some(cb) = entry.callback.clone()
                {
                    entry.resume_requested = false;
                    Action::InvokeResume(cb)
                } else {
                    let now = Instant::now();
                    let pause_changed = entry.last_paused != is_paused;
                    let percent_changed = entry.last_percent != percent_complete;
                    let elapsed_ok = entry.last_progress_emit.is_none_or(|prev| {
                        now.saturating_duration_since(prev) >= PROGRESS_THROTTLE
                    });
                    if entry.last_progress_emit.is_none()
                        || pause_changed
                        || percent_changed
                        || elapsed_ok
                    {
                        entry.last_progress_emit = Some(now);
                        entry.last_percent = percent_complete;
                        entry.last_paused = is_paused;
                        Action::EmitProgress(HelperExtensionEvent::DownloadProgress {
                            download_id,
                            view_id: entry.view_id,
                            full_path: entry.full_path.to_string_lossy().into_owned(),
                            received_bytes,
                            total_bytes,
                            percent_complete,
                            current_speed,
                            is_paused,
                            is_private: entry.is_private,
                        })
                    } else {
                        Action::None
                    }
                }
            } else {
                Action::None
            }
        };

        match action {
            Action::None => {}
            Action::InvokeCancel(cb) => cb.cancel(),
            Action::InvokePause(cb) => cb.pause(),
            Action::InvokeResume(cb) => cb.resume(),
            Action::EmitProgress(ev) => (self.emit)(ev),
            Action::FinalizeComplete {
                view_id,
                url,
                origin_url,
                full_path,
                mime_type,
                is_private,
            } => {
                // Ensure completed files never gain executable bits (`docs/downloads-media.md` §1.2).
                strip_executable_bits(&full_path);

                let origin_xattr_written = if !is_private && write_origin_xattr {
                    let (cleaned_origin, _) = strip_tracking_params(&origin_url);
                    write_origin_url_xattr(&full_path, &cleaned_origin)
                } else {
                    false
                };

                (self.emit)(HelperExtensionEvent::DownloadCompleted {
                    download_id,
                    view_id,
                    url,
                    full_path: full_path.to_string_lossy().into_owned(),
                    mime_type,
                    received_bytes,
                    total_bytes,
                    is_private,
                    origin_xattr_written,
                });
            }
            Action::FinalizeCancelled {
                view_id,
                requested_path,
                full_path,
                interrupted,
                is_private,
            } => {
                let partial_removed = cleanup_partial_download_files(&requested_path, &full_path);
                let reported_path = if !full_path.as_os_str().is_empty() {
                    full_path
                } else {
                    requested_path
                };
                (self.emit)(HelperExtensionEvent::DownloadCancelled {
                    download_id,
                    view_id,
                    full_path: reported_path.to_string_lossy().into_owned(),
                    interrupted,
                    partial_removed,
                    is_private,
                });
            }
        }
    }
}

wrap_download_handler! {
    struct OmasiumDownloadHandler {
        runtime: Arc<DownloadMediaRuntime>,
        view_id: u64,
    }

    impl DownloadHandler {
        fn can_download(
            &self,
            _browser: Option<&mut Browser>,
            _url: Option<&CefString>,
            _request_method: Option<&CefString>,
        ) -> i32 {
            1
        }

        fn on_before_download(
            &self,
            _browser: Option<&mut Browser>,
            download_item: Option<&mut DownloadItem>,
            suggested_name: Option<&CefString>,
            callback: Option<&mut BeforeDownloadCallback>,
        ) -> i32 {
            let (Some(item), Some(cb)) = (download_item, callback) else {
                return 0;
            };
            let name = suggested_name
                .map(ToString::to_string)
                .unwrap_or_else(|| CefString::from(&item.suggested_file_name()).to_string());
            self.runtime
                .handle_before_download(self.view_id, item, &name, cb)
        }

        fn on_download_updated(
            &self,
            _browser: Option<&mut Browser>,
            download_item: Option<&mut DownloadItem>,
            callback: Option<&mut DownloadItemCallback>,
        ) {
            let Some(item) = download_item else {
                return;
            };
            self.runtime
                .handle_download_updated(self.view_id, item, callback);
        }
    }
}

wrap_dev_tools_message_observer! {
    struct MediaCdpObserver {
        runtime: Arc<DownloadMediaRuntime>,
        view_id: u64,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_event(
            &self,
            _browser: Option<&mut Browser>,
            method: Option<&CefString>,
            params: Option<&[u8]>,
        ) {
            let Some(method) = method else {
                return;
            };
            if method.to_string() != "Runtime.bindingCalled" {
                return;
            }
            let Some(bytes) = params else {
                return;
            };
            let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(bytes) else {
                return;
            };
            if parsed.get("name").and_then(|v| v.as_str()) != Some("__omasiumAudioState") {
                return;
            }
            if let Some(payload)=parsed.get("payload").and_then(|v|v.as_str())
                && let Some(flags)=payload.strip_prefix("media:")
            {
                if let [code @ b'2'..=b'4',h264 @ b'0'..=b'1',aac @ b'0'..=b'1']=flags.as_bytes(){
                    let Some(document) = self.runtime.audio.lock().unwrap().get(&self.view_id).map(|s|s.document) else {return;};
                    (self.runtime.emit)(HelperExtensionEvent::MediaError {
                        view_id: self.view_id, document, code: code - b'0', h264: *h264 == b'1', aac: *aac == b'1',
                    });
                }
                return;
            }
            let audible = parsed
                .get("payload")
                .and_then(|v| v.as_str())
                .is_some_and(|p| p == "1" || p == "true");
            self.runtime
                .on_audible_playback_changed(self.view_id, audible);
        }
    }
}

// ============================================================================
// Filesystem Hygiene, Partial Cleanup & Linux `user.xdg.origin.url` xattr
// ============================================================================

/// Sanitize a suggested download filename and pick a non-colliding path inside `dir`.
fn resolve_unique_download_path(
    dir: &Path,
    suggested_name: &str,
    active_paths: &HashSet<PathBuf>,
) -> PathBuf {
    let raw_name = Path::new(suggested_name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(suggested_name);
    let sanitized: String = raw_name
        .chars()
        .filter(|&c| !c.is_control() && c != '/' && c != '\\' && c != '\0')
        .collect();
    let trimmed = sanitized.trim().trim_start_matches('.');
    let base_name = if trimmed.is_empty() {
        "download"
    } else {
        trimmed
    };

    let candidate = dir.join(base_name);
    if !candidate.exists() && !active_paths.contains(&candidate) {
        return candidate;
    }

    let (stem, ext) = match base_name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s, Some(e)),
        _ => (base_name, None),
    };
    for idx in 1..10_000_u32 {
        let name = match ext {
            Some(e) => format!("{stem} ({idx}).{e}"),
            None => format!("{stem} ({idx})"),
        };
        let next = dir.join(name);
        if !next.exists() && !active_paths.contains(&next) {
            return next;
        }
    }
    dir.join(format!("{stem}-{}", std::process::id()))
}

/// Remove any leftover partial download file or Chromium `.crdownload` staging file.
fn cleanup_partial_download_files(requested_path: &Path, full_path: &Path) -> bool {
    let mut candidates = HashSet::new();
    for path in [requested_path, full_path] {
        if path.as_os_str().is_empty() {
            continue;
        }
        candidates.insert(path.to_path_buf());
        let mut crdownload = path.as_os_str().to_os_string();
        crdownload.push(".crdownload");
        candidates.insert(PathBuf::from(crdownload));
    }

    let mut all_clean = true;
    for path in candidates {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => all_clean = false,
        }
    }
    all_clean
}

/// Strip executable mode bits (`0o111`) so downloaded binaries/scripts are never executable.
fn strip_executable_bits(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(path) {
            let mode = meta.permissions().mode();
            let safe_mode = mode & !0o111;
            if safe_mode != mode {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(safe_mode));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// Write standard Linux `user.xdg.origin.url` provenance extended attribute.
/// Returns `true` on success, `false` if unsupported or empty.
fn write_origin_url_xattr(path: &Path, origin_url: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        if origin_url.is_empty() || !path.exists() {
            return false;
        }
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        let Ok(c_name) = CString::new(XDG_ORIGIN_URL_XATTR) else {
            return false;
        };
        let val = origin_url.as_bytes();
        // SAFETY: `c_path` and `c_name` are valid NUL-terminated C strings, and `val`
        // points to `val.len()` readable bytes for the duration of the syscall.
        let rc = unsafe {
            libc::setxattr(
                c_path.as_ptr(),
                c_name.as_ptr(),
                val.as_ptr().cast(),
                val.len(),
                0,
            )
        };
        rc == 0
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, origin_url);
        false
    }
}

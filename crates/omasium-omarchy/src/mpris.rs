//! Native Linux MPRIS2 Service (`BWB-1688` — `org.mpris.MediaPlayer2.omasium`).
//!
//! Integrates Omasium with Omarchy's hardware media keys (`XF86AudioPlay`,
//! `XF86AudioPause`, `XF86AudioNext`, `XF86AudioPrev`, `Shift+XF86AudioPlay`),
//! lock screen media controls, and shell media widgets over the session D-Bus via
//! `zbus` (`docs/downloads-media.md` §2.2).
//!
//! Safety & hygiene invariants:
//! - **Zero zombie state:** the instant the last eligible media tab stops or closes,
//!   playback status transitions immediately to `Stopped`, `CanControl` becomes `false`,
//!   and all metadata is cleared.
//! - **Strict Private-window privacy (`MprisPrivateMode::Hide | Generic`):**
//!   - `Hide` *(default)*: Private tabs are completely invisible to MPRIS — zero bus
//!     metadata, zero playback status, and zero transport leakage.
//!   - `Generic`: Exposes playback transport controls only with fixed title
//!     `"Private playback"`, opaque track ID, and zero URL, artwork, artist, album,
//!     or duration leakage.

use crate::error::OmarchyError;
use omasium_config::{MediaConfig, MprisPrivateMode};
use omasium_core::TabId;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

/// Well-known session D-Bus name owned by Omasium's MPRIS2 service.
pub const MPRIS_BUS_NAME: &str = "org.mpris.MediaPlayer2.omasium";

/// Standard MPRIS2 D-Bus object path.
pub const MPRIS_OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";

/// MPRIS2 `Identity` property value.
pub const MPRIS_IDENTITY: &str = "Omasium";

/// MPRIS2 `DesktopEntry` property value (matches `omasium.desktop`).
pub const MPRIS_DESKTOP_ENTRY: &str = "omasium";

/// Fixed metadata title exposed when `mpris_private = "generic"`.
pub const PRIVATE_PLAYBACK_TITLE: &str = "Private playback";

/// Opaque track ID path used in `mpris_private = "generic"` mode (never leaks `TabId`).
pub const PRIVATE_TRACK_OBJECT_PATH: &str = "/org/mpris/MediaPlayer2/omasium/private";

/// Standard MPRIS2 `PlaybackStatus` enum.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MediaPlaybackStatus {
    Playing,
    Paused,
    #[default]
    Stopped,
}

impl MediaPlaybackStatus {
    /// Exact MPRIS2 specification string (`"Playing"`, `"Paused"`, or `"Stopped"`).
    #[must_use]
    pub const fn as_mpris_str(self) -> &'static str {
        match self {
            Self::Playing => "Playing",
            Self::Paused => "Paused",
            Self::Stopped => "Stopped",
        }
    }
}

/// Media state reported by a single browser tab into [`MprisController`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaTabState {
    pub tab_id: TabId,
    pub is_private: bool,
    pub status: MediaPlaybackStatus,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
    /// Track duration in microseconds (`mpris:length`), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length_us: Option<i64>,
    pub can_go_next: bool,
    pub can_go_previous: bool,
}

impl MediaTabState {
    /// Convenience constructor for a playing/paused media tab.
    #[must_use]
    pub fn new(
        tab_id: TabId,
        is_private: bool,
        status: MediaPlaybackStatus,
        title: impl Into<String>,
    ) -> Self {
        Self {
            tab_id,
            is_private,
            status,
            title: title.into(),
            artist: None,
            album: None,
            url: None,
            artwork_url: None,
            length_us: None,
            can_go_next: false,
            can_go_previous: false,
        }
    }
}

/// Typed projection of MPRIS2 `Metadata` (`a{sv}`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MprisMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artist: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length_us: Option<i64>,
}

impl MprisMetadata {
    /// Completely empty metadata (emitted when stopped or hidden).
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Strict privacy-safe generic metadata for `MprisPrivateMode::Generic`.
    #[must_use]
    pub fn private_generic() -> Self {
        Self {
            track_id: Some(PRIVATE_TRACK_OBJECT_PATH.to_owned()),
            title: Some(PRIVATE_PLAYBACK_TITLE.to_owned()),
            artist: Vec::new(),
            album: None,
            url: None,
            art_url: None,
            length_us: None,
        }
    }

    /// Whether no metadata keys are present.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.track_id.is_none()
            && self.title.is_none()
            && self.artist.is_empty()
            && self.album.is_none()
            && self.url.is_none()
            && self.art_url.is_none()
            && self.length_us.is_none()
    }

    /// Convert into the exact D-Bus `a{sv}` dictionary required by `org.mpris.MediaPlayer2.Player.Metadata`.
    #[must_use]
    pub fn to_dbus_map(&self) -> HashMap<String, OwnedValue> {
        let mut map: HashMap<String, OwnedValue> = HashMap::new();
        if let Some(track_id) = &self.track_id
            && let Ok(path) = ObjectPath::try_from(track_id.as_str())
        {
            let owned_path: OwnedObjectPath = path.into();
            if let Ok(val) = OwnedValue::try_from(Value::from(owned_path)) {
                map.insert("mpris:trackid".to_owned(), val);
            }
        }
        if let Some(title) = &self.title
            && let Ok(val) = OwnedValue::try_from(Value::from(title.as_str()))
        {
            map.insert("xesam:title".to_owned(), val);
        }
        if !self.artist.is_empty()
            && let Ok(val) = OwnedValue::try_from(Value::from(self.artist.clone()))
        {
            map.insert("xesam:artist".to_owned(), val);
        }
        if let Some(album) = &self.album
            && !album.is_empty()
            && let Ok(val) = OwnedValue::try_from(Value::from(album.as_str()))
        {
            map.insert("xesam:album".to_owned(), val);
        }
        if let Some(url) = &self.url
            && !url.is_empty()
            && let Ok(val) = OwnedValue::try_from(Value::from(url.as_str()))
        {
            map.insert("xesam:url".to_owned(), val);
        }
        if let Some(art_url) = &self.art_url
            && !art_url.is_empty()
            && let Ok(val) = OwnedValue::try_from(Value::from(art_url.as_str()))
        {
            map.insert("mpris:artUrl".to_owned(), val);
        }
        if let Some(len) = self.length_us
            && len >= 0
            && let Ok(val) = OwnedValue::try_from(Value::from(len))
        {
            map.insert("mpris:length".to_owned(), val);
        }
        map
    }
}

/// Complete MPRIS2 player snapshot exposed on `org.mpris.MediaPlayer2.Player`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MprisSnapshot {
    pub has_active_player: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tab_id: Option<TabId>,
    pub is_private_generic: bool,
    pub playback_status: MediaPlaybackStatus,
    pub can_control: bool,
    pub can_play: bool,
    pub can_pause: bool,
    pub can_go_next: bool,
    pub can_go_previous: bool,
    pub metadata: MprisMetadata,
}

impl Default for MprisSnapshot {
    fn default() -> Self {
        Self {
            has_active_player: false,
            active_tab_id: None,
            is_private_generic: false,
            playback_status: MediaPlaybackStatus::Stopped,
            can_control: false,
            can_play: false,
            can_pause: false,
            can_go_next: false,
            can_go_previous: false,
            metadata: MprisMetadata::empty(),
        }
    }
}

/// Transport or window command dispatched when an MPRIS client (such as Omarchy's
/// hardware media keys or lock screen controls) invokes a D-Bus method.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MprisCommand {
    Play { tab_id: TabId },
    Pause { tab_id: TabId },
    PlayPause { tab_id: TabId },
    Next { tab_id: TabId },
    Previous { tab_id: TabId },
    Stop { tab_id: TabId },
    Raise,
    Quit,
}

#[derive(Clone, Debug)]
struct TrackedMediaTab {
    state: MediaTabState,
    updated_seq: u64,
}

#[derive(Debug)]
struct MprisInner {
    config: MediaConfig,
    tabs: BTreeMap<TabId, TrackedMediaTab>,
    next_seq: u64,
    command_tx: Option<async_channel::Sender<MprisCommand>>,
    recorded_commands: VecDeque<MprisCommand>,
}

/// Headless-testable, thread-safe MPRIS2 playback & privacy controller (`BWB-1688`).
#[derive(Debug)]
pub struct MprisController {
    inner: Mutex<MprisInner>,
}

impl Default for MprisController {
    fn default() -> Self {
        Self::new(MediaConfig::default())
    }
}

impl MprisController {
    /// Create a controller governed by `omasium-config`'s [`MediaConfig`].
    #[must_use]
    pub fn new(config: MediaConfig) -> Self {
        Self {
            inner: Mutex::new(MprisInner {
                config,
                tabs: BTreeMap::new(),
                next_seq: 1,
                command_tx: None,
                recorded_commands: VecDeque::new(),
            }),
        }
    }

    /// Create a controller wired to an outbound [`MprisCommand`] channel.
    #[must_use]
    pub fn with_command_channel(
        config: MediaConfig,
        tx: async_channel::Sender<MprisCommand>,
    ) -> Self {
        let ctrl = Self::new(config);
        ctrl.inner.lock().command_tx = Some(tx);
        ctrl
    }

    /// Update media configuration live (e.g. toggling `mpris` or `mpris_private`).
    pub fn set_config(&self, config: MediaConfig) {
        self.inner.lock().config = config;
    }

    /// Read the active [`MediaConfig`].
    #[must_use]
    pub fn config(&self) -> MediaConfig {
        self.inner.lock().config.clone()
    }

    /// Update or register a media tab's playback state.
    ///
    /// **Zero zombie state:** if `state.status == MediaPlaybackStatus::Stopped`, the tab
    /// is removed immediately rather than lingering as a stale stopped player.
    pub fn update_tab(&self, state: MediaTabState) {
        let mut inner = self.inner.lock();
        if state.status == MediaPlaybackStatus::Stopped {
            inner.tabs.remove(&state.tab_id);
            return;
        }
        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.saturating_add(1);
        inner.tabs.insert(
            state.tab_id,
            TrackedMediaTab {
                state,
                updated_seq: seq,
            },
        );
    }

    /// Remove a tab immediately when it closes or navigates away from media.
    pub fn remove_tab(&self, tab_id: TabId) -> bool {
        self.inner.lock().tabs.remove(&tab_id).is_some()
    }

    /// Clear every tracked media tab immediately (e.g. browser shutdown).
    pub fn clear_all(&self) {
        self.inner.lock().tabs.clear();
    }

    /// Compute the current privacy-filtered [`MprisSnapshot`].
    #[must_use]
    pub fn snapshot(&self) -> MprisSnapshot {
        let inner = self.inner.lock();
        build_snapshot(&inner)
    }

    /// Current MPRIS2 `PlaybackStatus`.
    #[must_use]
    pub fn playback_status(&self) -> MediaPlaybackStatus {
        self.snapshot().playback_status
    }

    /// Current MPRIS2 `CanControl`.
    #[must_use]
    pub fn can_control(&self) -> bool {
        self.snapshot().can_control
    }

    /// Current MPRIS2 `Metadata`.
    #[must_use]
    pub fn metadata(&self) -> MprisMetadata {
        self.snapshot().metadata
    }

    /// Drain recorded [`MprisCommand`]s (primarily for deterministic headless tests).
    #[must_use]
    pub fn drain_commands(&self) -> Vec<MprisCommand> {
        self.inner.lock().recorded_commands.drain(..).collect()
    }

    /// Handle MPRIS2 `Play()` invocation.
    pub fn handle_play(&self) -> Option<MprisCommand> {
        self.dispatch_transport(|tab| MprisCommand::Play { tab_id: tab.tab_id })
    }

    /// Handle MPRIS2 `Pause()` invocation.
    pub fn handle_pause(&self) -> Option<MprisCommand> {
        self.dispatch_transport(|tab| MprisCommand::Pause { tab_id: tab.tab_id })
    }

    /// Handle MPRIS2 `PlayPause()` invocation.
    pub fn handle_play_pause(&self) -> Option<MprisCommand> {
        self.dispatch_transport(|tab| MprisCommand::PlayPause { tab_id: tab.tab_id })
    }

    /// Handle MPRIS2 `Next()` invocation.
    pub fn handle_next(&self) -> Option<MprisCommand> {
        let mut inner = self.inner.lock();
        let active = select_active_tab(&inner)?;
        if !active.can_go_next {
            return None;
        }
        let cmd = MprisCommand::Next {
            tab_id: active.tab_id,
        };
        record_and_send(&mut inner, cmd);
        Some(cmd)
    }

    /// Handle MPRIS2 `Previous()` invocation.
    pub fn handle_previous(&self) -> Option<MprisCommand> {
        let mut inner = self.inner.lock();
        let active = select_active_tab(&inner)?;
        if !active.can_go_previous {
            return None;
        }
        let cmd = MprisCommand::Previous {
            tab_id: active.tab_id,
        };
        record_and_send(&mut inner, cmd);
        Some(cmd)
    }

    /// Handle MPRIS2 `Stop()` invocation.
    ///
    /// Removes the stopped active tab immediately so MPRIS drops cleanly to `Stopped`
    /// without lingering zombie state.
    pub fn handle_stop(&self) -> Option<MprisCommand> {
        let mut inner = self.inner.lock();
        let active = select_active_tab(&inner)?;
        let tab_id = active.tab_id;
        inner.tabs.remove(&tab_id);
        let cmd = MprisCommand::Stop { tab_id };
        record_and_send(&mut inner, cmd);
        Some(cmd)
    }

    /// Handle MPRIS2 `Raise()` invocation on `org.mpris.MediaPlayer2`.
    pub fn handle_raise(&self) -> MprisCommand {
        let mut inner = self.inner.lock();
        record_and_send(&mut inner, MprisCommand::Raise);
        MprisCommand::Raise
    }

    /// Handle MPRIS2 `Quit()` invocation on `org.mpris.MediaPlayer2`.
    pub fn handle_quit(&self) -> MprisCommand {
        let mut inner = self.inner.lock();
        record_and_send(&mut inner, MprisCommand::Quit);
        MprisCommand::Quit
    }

    fn dispatch_transport<F>(&self, build: F) -> Option<MprisCommand>
    where
        F: FnOnce(&MediaTabState) -> MprisCommand,
    {
        let mut inner = self.inner.lock();
        let active = select_active_tab(&inner)?;
        let cmd = build(active);
        record_and_send(&mut inner, cmd);
        Some(cmd)
    }
}

fn select_active_tab(inner: &MprisInner) -> Option<&MediaTabState> {
    if !inner.config.mpris {
        return None;
    }
    let allow_private = inner.config.mpris_private == MprisPrivateMode::Generic;
    inner
        .tabs
        .values()
        .filter(|entry| {
            entry.state.status != MediaPlaybackStatus::Stopped
                && (allow_private || !entry.state.is_private)
        })
        .max_by_key(|entry| {
            let playing_priority = u8::from(entry.state.status == MediaPlaybackStatus::Playing);
            (playing_priority, entry.updated_seq)
        })
        .map(|entry| &entry.state)
}

fn build_snapshot(inner: &MprisInner) -> MprisSnapshot {
    let Some(tab) = select_active_tab(inner) else {
        return MprisSnapshot::default();
    };

    if tab.is_private {
        // Only reachable when `mpris_private == MprisPrivateMode::Generic`.
        // Never expose real title, artist, album, URL, artwork, duration, or TabId.
        return MprisSnapshot {
            has_active_player: true,
            active_tab_id: Some(tab.tab_id),
            is_private_generic: true,
            playback_status: tab.status,
            can_control: true,
            can_play: true,
            can_pause: true,
            can_go_next: tab.can_go_next,
            can_go_previous: tab.can_go_previous,
            metadata: MprisMetadata::private_generic(),
        };
    }

    let artist = tab
        .artist
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(|a| vec![a.to_owned()])
        .unwrap_or_default();
    let title = tab.title.trim();
    let metadata = MprisMetadata {
        track_id: Some(tab_track_object_path(tab.tab_id)),
        title: (!title.is_empty()).then(|| title.to_owned()),
        artist,
        album: tab
            .album
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        url: tab
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        art_url: tab
            .artwork_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        length_us: tab.length_us.filter(|len| *len >= 0),
    };

    MprisSnapshot {
        has_active_player: true,
        active_tab_id: Some(tab.tab_id),
        is_private_generic: false,
        playback_status: tab.status,
        can_control: true,
        can_play: true,
        can_pause: true,
        can_go_next: tab.can_go_next,
        can_go_previous: tab.can_go_previous,
        metadata,
    }
}

fn tab_track_object_path(tab_id: TabId) -> String {
    let sanitized: String = tab_id
        .to_string()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("/org/mpris/MediaPlayer2/omasium/tab/{sanitized}")
}

fn record_and_send(inner: &mut MprisInner, cmd: MprisCommand) {
    if let Some(tx) = &inner.command_tx {
        let _ = tx.try_send(cmd);
    }
    inner.recorded_commands.push_back(cmd);
}

// ---------------------------------------------------------------------------
// Native `zbus` D-Bus MPRIS2 Interfaces (`org.mpris.MediaPlayer2` + `.Player`)
// ---------------------------------------------------------------------------

/// `org.mpris.MediaPlayer2` root D-Bus interface.
#[derive(Clone, Debug)]
pub struct MprisRootInterface {
    controller: Arc<MprisController>,
}

impl MprisRootInterface {
    #[must_use]
    pub const fn new(controller: Arc<MprisController>) -> Self {
        Self { controller }
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl MprisRootInterface {
    fn raise(&self) {
        let _ = self.controller.handle_raise();
    }

    fn quit(&self) {
        let _ = self.controller.handle_quit();
    }

    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn identity(&self) -> &'static str {
        MPRIS_IDENTITY
    }

    #[zbus(property)]
    fn desktop_entry(&self) -> &'static str {
        MPRIS_DESKTOP_ENTRY
    }

    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        vec!["http".to_owned(), "https".to_owned()]
    }

    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        vec![
            "audio/mpeg".to_owned(),
            "audio/ogg".to_owned(),
            "audio/webm".to_owned(),
            "video/mp4".to_owned(),
            "video/webm".to_owned(),
        ]
    }
}

/// `org.mpris.MediaPlayer2.Player` D-Bus interface backed by [`MprisController`].
#[derive(Clone, Debug)]
pub struct MprisPlayerInterface {
    controller: Arc<MprisController>,
}

impl MprisPlayerInterface {
    #[must_use]
    pub const fn new(controller: Arc<MprisController>) -> Self {
        Self { controller }
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl MprisPlayerInterface {
    fn play(&self) {
        let _ = self.controller.handle_play();
    }

    fn pause(&self) {
        let _ = self.controller.handle_pause();
    }

    fn play_pause(&self) {
        let _ = self.controller.handle_play_pause();
    }

    fn next(&self) {
        let _ = self.controller.handle_next();
    }

    fn previous(&self) {
        let _ = self.controller.handle_previous();
    }

    fn stop(&self) {
        let _ = self.controller.handle_stop();
    }

    #[zbus(property)]
    fn playback_status(&self) -> String {
        self.controller.playback_status().as_mpris_str().to_owned()
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        self.controller.metadata().to_dbus_map()
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.controller.snapshot().can_go_next
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.controller.snapshot().can_go_previous
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.controller.snapshot().can_play
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.controller.snapshot().can_pause
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        self.controller.can_control()
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        1.0
    }
}

/// Live session D-Bus handle owning `org.mpris.MediaPlayer2.omasium`.
pub struct MprisDbusService {
    connection: zbus::Connection,
    controller: Arc<MprisController>,
}

impl MprisDbusService {
    /// Connect to the session D-Bus, register both MPRIS2 interfaces at `/org/mpris/MediaPlayer2`,
    /// and acquire `org.mpris.MediaPlayer2.omasium`.
    pub async fn start(controller: Arc<MprisController>) -> Result<Self, OmarchyError> {
        if !controller.config().mpris {
            return Err(OmarchyError::MprisDisabled);
        }
        let root_iface = MprisRootInterface::new(Arc::clone(&controller));
        let player_iface = MprisPlayerInterface::new(Arc::clone(&controller));
        let connection = zbus::connection::Builder::session()
            .map_err(|e| OmarchyError::MprisDbus(e.to_string()))?
            .name(MPRIS_BUS_NAME)
            .map_err(|e| OmarchyError::MprisDbus(e.to_string()))?
            .serve_at(MPRIS_OBJECT_PATH, root_iface)
            .map_err(|e| OmarchyError::MprisDbus(e.to_string()))?
            .serve_at(MPRIS_OBJECT_PATH, player_iface)
            .map_err(|e| OmarchyError::MprisDbus(e.to_string()))?
            .build()
            .await
            .map_err(|e| OmarchyError::MprisDbus(e.to_string()))?;

        Ok(Self {
            connection,
            controller,
        })
    }

    /// Borrow the underlying [`MprisController`].
    #[must_use]
    pub fn controller(&self) -> &Arc<MprisController> {
        &self.controller
    }

    /// Emit `PropertiesChanged` notifications on D-Bus so Omarchy media widgets and
    /// lock screens immediately reflect playback transitions and zero-zombie teardown.
    pub async fn notify_properties_changed(&self) -> Result<(), OmarchyError> {
        let iface_ref = self
            .connection
            .object_server()
            .interface::<_, MprisPlayerInterface>(MPRIS_OBJECT_PATH)
            .await
            .map_err(|e| OmarchyError::MprisDbus(e.to_string()))?;
        let emitter = iface_ref.signal_emitter();
        let iface = iface_ref.get().await;
        iface
            .playback_status_changed(emitter)
            .await
            .map_err(|e| OmarchyError::MprisDbus(e.to_string()))?;
        iface
            .metadata_changed(emitter)
            .await
            .map_err(|e| OmarchyError::MprisDbus(e.to_string()))?;
        iface
            .can_control_changed(emitter)
            .await
            .map_err(|e| OmarchyError::MprisDbus(e.to_string()))?;
        iface
            .can_play_changed(emitter)
            .await
            .map_err(|e| OmarchyError::MprisDbus(e.to_string()))?;
        iface
            .can_pause_changed(emitter)
            .await
            .map_err(|e| OmarchyError::MprisDbus(e.to_string()))?;
        iface
            .can_go_next_changed(emitter)
            .await
            .map_err(|e| OmarchyError::MprisDbus(e.to_string()))?;
        iface
            .can_go_previous_changed(emitter)
            .await
            .map_err(|e| OmarchyError::MprisDbus(e.to_string()))?;
        Ok(())
    }

    /// Clear active state, emit final `Stopped` / empty metadata update, and release
    /// `org.mpris.MediaPlayer2.omasium` cleanly so no zombie bus entry persists.
    pub async fn shutdown(self) -> Result<(), OmarchyError> {
        self.controller.clear_all();
        let _ = self.notify_properties_changed().await;
        let _ = self.connection.release_name(MPRIS_BUS_NAME).await;
        Ok(())
    }
}

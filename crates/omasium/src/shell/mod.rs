//! Multi-tab GPUI browser shell (`Phase 5.1` + `Phase 5.2A`: `BWB-1495`–`BWB-1498`,
//! `BWB-1504`–`BWB-1507`, `BWB-1512`–`BWB-1517`, `BWB-1520`).
//!
//! - [`layout`]: Pixel-stable 30 px zero-jump top chrome bar, resizable/maximizable
//!   Right Panel, and dock-vs-overlay rules with 32 px hysteresis.
//! - [`origin`]: Inspectable origin classification & conspicuous insecure HTTP warning.
//! - [`shortcuts`]: Direct key map, 180 ms held-`Ctrl` hints, explicit 8-tier Escape stack,
//!   and `F6` / `Shift+F6` focus region cycling.
//! - [`host_protocol`]: Multi-tab wire protocol shared with `omasium-cef --live`.
//! - [`cef_engine`]: Live `omasium-core::BrowserState` + `omasium-engine::Engine` + `omasium-store::Store` controller.
//! - [`palette`]: Mixed ranked `Ctrl+K` / `Ctrl+Shift+P` search & command palette (`>` / `@`).
//! - [`switcher`]: Frozen single-column `Ctrl+Tab` recent-tab switcher.
//! - [`reader_view`]: Native GPUI Reader Mode (`Ctrl+Alt+R` / `Ctrl+Alt+M`) & `DocumentAst` renderer.
//! - [`archive`]: Unified full-width 5-scope Archive (`Ctrl+H` / `Ctrl+J`) backed by SQLite FTS5.
//! - [`agent_tab`]: Lazy-spawned minimal Omarchy default agent PTY (`omarchy agent --inline`).
//! - [`topbar`], [`rail`], [`panel`], [`views`]: GPUI view renderers.

pub mod agent_tab;
pub mod archive;
pub mod automation_bridge;
pub mod broker_bridge;
pub mod cef_engine;
pub mod context_menu;
pub mod desktop_drag;
pub mod devtools;
pub mod extensions;
pub mod find_bar;
pub mod host_protocol;
pub mod icons;
pub mod layout;
pub mod omarchy_bridge;
pub mod origin;
pub mod overview;
pub mod palette;
pub mod panel;
pub mod panel_history_downloads;
pub mod panel_kit;
pub mod passkey_modal;
pub mod peek_pip;
pub mod permissions;
pub mod rail;
pub mod reader_view;
pub mod settings;
pub mod shortcut_guide;
pub mod shortcuts;
pub mod switcher;
pub mod sync_bridge;
pub mod terminal_vt;
pub mod topbar;
pub mod trust_surfaces;
pub mod vault_picker;
pub mod views;

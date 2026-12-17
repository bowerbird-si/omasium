//! Multi-tab GPUI browser shell (`Phase 5.1`: `BWB-1495`–`BWB-1498`).
//!
//! - [`layout`]: Pixel-stable 30 px zero-jump top chrome bar & dock-vs-overlay rules.
//! - [`origin`]: Inspectable origin classification & conspicuous insecure HTTP warning.
//! - [`shortcuts`]: Direct key map & 180 ms held-`Ctrl` in-place `1..9` hint state machine.
//! - [`host_protocol`]: Multi-tab wire protocol shared with `omasium-cef --live`.
//! - [`cef_engine`]: Live `omasium-core::BrowserState` + `omasium-engine::Engine` + `omasium-store::Store` controller.
//! - [`topbar`], [`rail`], [`panel`], [`views`]: GPUI view renderers.

pub mod cef_engine;
pub mod host_protocol;
pub mod layout;
pub mod origin;
pub mod panel;
pub mod rail;
pub mod shortcuts;
pub mod topbar;
pub mod views;

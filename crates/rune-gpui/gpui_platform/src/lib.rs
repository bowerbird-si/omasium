//! Starts an app on Rune.
use std::rc::Rc;

use gpui::{App, AssetSource};

pub struct Application {
    assets: Rc<dyn AssetSource>,
    headless: bool,
}
pub fn application() -> Application {
    Application {
        assets: Rc::new(()),
        headless: false,
    }
}
/// An app whose windows are never drawn, for tests.
pub fn headless() -> Application {
    Application {
        headless: true,
        ..application()
    }
}
impl Application {
    pub fn with_assets(mut self, assets: impl AssetSource) -> Self {
        self.assets = Rc::new(assets);
        self
    }
    pub fn run(self, start: impl FnOnce(&mut App) + 'static) {
        if self.headless {
            gpui::run_headless(self.assets, start);
        } else {
            gpui::run(self.assets, start);
        }
    }
}

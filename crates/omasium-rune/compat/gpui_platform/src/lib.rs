//! Starts an app on Rune.
use std::rc::Rc;

use gpui::{App, AssetSource};

pub struct Application {
    assets: Rc<dyn AssetSource>,
}
pub fn application() -> Application {
    Application {
        assets: Rc::new(()),
    }
}
impl Application {
    pub fn with_assets(mut self, assets: impl AssetSource) -> Self {
        self.assets = Rc::new(assets);
        self
    }
    pub fn run(self, start: impl FnOnce(&mut App) + 'static) {
        gpui::run(self.assets, start);
    }
}

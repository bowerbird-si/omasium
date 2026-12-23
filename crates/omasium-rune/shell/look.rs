//! What Omasium has that [`gpui::look`] should treat specially. `OMASIUM_RUNE_LOOK=plain` goes
//! without, for comparing the two shells pixel by pixel.
use std::any::Any;
use std::hash::{DefaultHasher, Hash, Hasher};

use gpui::look::{Entrance, Look};
use gpui::rune::Edge;

use crate::shell::rail::RailDragItem;

pub fn install() {
    if std::env::var_os("OMASIUM_RUNE_LOOK").is_some_and(|look| look == "plain") {
        return;
    }
    gpui::look::install(Look {
        identity,
        entrances: &[
            ("browser-rail", Entrance::Slide(Edge::Leading)),
            ("browser-right-panel", Entrance::Slide(Edge::Trailing)),
            ("shell-status-toast", Entrance::Rise),
            ("find-in-page-bar", Entrance::Drop),
        ],
        page_inset: 7.0,
        page_radius: 9.0,
    });
}

/// The rail numbers its rows, so a row has to be told by the tab it is for.
fn identity(dragged: &dyn Any) -> Option<(&'static str, u64)> {
    Some(match dragged.downcast_ref()? {
        RailDragItem::Tab { tab_id, .. } => ("tab", hash(tab_id)),
        RailDragItem::Pin { pin_id, .. } => ("pin", hash(pin_id)),
    })
}
fn hash(id: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    id.hash(&mut hasher);
    hasher.finish()
}

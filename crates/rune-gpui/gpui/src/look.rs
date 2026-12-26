//! Where the Rune shell is meant to look better than the original instead of the same.
//!
//! GPUI draws every change at once, and so does this crate unless an app installs a [`Look`]. With
//! one, what floats pops in, tabs slide to their new places, side panels push the page aside, and
//! pages sit in a rounded frame. Everything else still lands at once: Rune's default is to fade
//! whatever comes and goes, which shows two pages through each other when a panel opens.
use std::any::Any;
use std::sync::OnceLock;

use rune::tok::motion::{GLIDE, GLIDE_EXIT, POP, POP_EXIT, SNAP};
use rune::{Anim, Curve, Easing, Edge, El, Spring, Transition, Vec2, el};

use crate::color::rune_color;
use crate::{
    AnyElement, App, Background, ElementId, Hsla, Length, Role, SharedString, StyleRefinement,
};

/// How an element with a certain id comes and goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entrance {
    /// From a side of the window, moving what is next to it along.
    Slide(Edge),
    /// Up into place from a little below.
    Rise,
    /// Down into place from a little above.
    Drop,
}

/// An element about to be drawn, for a look to change.
pub struct Part<'a> {
    pub id: Option<&'a ElementId>,
    pub role: Option<Role>,
    /// Whether it is on, for a switch or a box to tick.
    pub toggled: Option<bool>,
    pub label: &'a mut Option<SharedString>,
    pub style: &'a mut StyleRefinement,
    pub hover: Option<&'a mut StyleRefinement>,
    pub children: &'a mut Vec<AnyElement>,
    /// The choice this is an option of. Its fill then glides over from the option chosen before.
    pub option_of: Option<SharedString>,
    /// Shows this as a page, on a rounded card in a frame of this colour.
    pub framed: Option<Hsla>,
}

pub struct Look {
    /// Restyles every element, whether or not it has an id.
    pub restyle: fn(&mut Part, &App),
    /// What a drag source stands for, so that it keeps its identity as it moves in a list.
    pub identity: fn(&dyn Any) -> Option<(&'static str, u64)>,
    pub entrances: &'static [(&'static str, Entrance)],
    /// The space around a page, on the right, at the bottom and on the left, and its corners.
    pub page_inset: f32,
    pub page_radius: f32,
}

static LOOK: OnceLock<Look> = OnceLock::new();

/// Goes before the first window opens.
pub fn install(look: Look) {
    let _ = LOOK.set(look);
}
pub(crate) fn installed() -> Option<&'static Look> {
    LOOK.get()
}

/// What an element tells the one around it about its motion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hint {
    Entrance(Entrance),
    Float { anchored: bool },
    Backdrop,
    Row,
}

impl Look {
    pub(crate) fn hint(
        &self,
        id: Option<&ElementId>,
        style: &StyleRefinement,
        occludes: bool,
        row: bool,
    ) -> Option<Hint> {
        if row {
            return Some(Hint::Row);
        }
        if let Some(ElementId::Name(id)) = id
            && let Some((_, entrance)) = self.entrances.iter().find(|(name, _)| *name == &**id)
        {
            return Some(Hint::Entrance(*entrance));
        }
        let absolute = style.absolute == Some(true);
        if style.shadow.iter().flatten().any(|s| !s.inset) {
            // A menu grows out of the corner it was opened at.
            let anchored = absolute && style.inset[0].is_some() && style.inset[3].is_some();
            return Some(Hint::Float { anchored });
        }
        let covers = style.inset.iter().all(|i| *i == Some(Length::Px(0.0)));
        let clear = style.bg.is_none_or(|Background(color)| color.a < 1.0);
        (absolute && covers && occludes && clear).then_some(Hint::Backdrop)
    }
}

const FADE_IN: Curve = Curve::Tween {
    duration: 0.14,
    easing: Easing::EASE_OUT,
};
const FADE_OUT: Curve = Curve::Tween {
    duration: 0.1,
    easing: Easing::EASE_IN,
};
/// Hovered fills are there at once, so that nothing feels late, and leave softly.
pub(crate) const HOVER: (Anim, Curve) = (
    Anim::INSTANT,
    Curve::Tween {
        duration: 0.16,
        easing: Easing::EASE_OUT,
    },
);
/// Rows that move past each other.
const ROWS: Spring = SNAP;

/// Gives `child` the motion `hint` asks for.
pub(crate) fn moving(child: El, hint: Hint) -> El {
    let faded = |t: Transition| t.combined(Transition::opacity());
    let child = child.animated_changes();
    match hint {
        Hint::Entrance(Entrance::Slide(edge)) => child
            .transition(Transition::move_edge(edge))
            .transition_motion(GLIDE, GLIDE_EXIT)
            .frame_motion(Anim::INSTANT),
        Hint::Entrance(e @ (Entrance::Rise | Entrance::Drop)) => {
            let from = if e == Entrance::Rise { 14.0 } else { -10.0 };
            child
                .transition(faded(Transition::offset(0.0, from)))
                .transition_motion(POP, POP_EXIT)
                .transition_opacity_motion(FADE_IN, FADE_OUT)
                .frame_motion(Anim::INSTANT)
        }
        Hint::Float { anchored } => {
            let scale = if anchored {
                Transition::scale_anchor(0.94, Vec2::ZERO)
            } else {
                Transition::scale(0.96)
            };
            child
                .transition(faded(scale))
                .transition_motion(POP, POP_EXIT)
                .transition_opacity_motion(FADE_IN, FADE_OUT)
                .frame_motion(Anim::INSTANT)
        }
        Hint::Backdrop => child
            .transition(Transition::opacity())
            .transition_motion(FADE_IN, FADE_OUT)
            .frame_motion(Anim::INSTANT),
        Hint::Row => row(child
            .transition(faded(Transition::offset(-10.0, 0.0)))
            .transition_motion(POP, POP_EXIT)
            .transition_opacity_motion(FADE_IN, FADE_OUT)),
    }
}
/// What is in something that moves, and changes at once itself.
pub(crate) fn still(child: El) -> El {
    child.instant_changes().transition(Transition::none())
}
/// Something in a list whose rows move.
pub(crate) fn row(child: El) -> El {
    child.animated_changes().motion(ROWS)
}
/// What stays when a panel next to it comes or goes: laid out at once where it ends up, and then
/// moved there as one, so that a page is only resized once.
pub(crate) fn pushed(child: El) -> El {
    child
        .animated_changes()
        .hold_landing_width()
        .frame_motion(GLIDE)
}
/// The chosen option's highlight, which moves from one to the next.
pub(crate) fn highlight(of: &str, fill: Hsla, radius: f32) -> El {
    el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .paint_order(-1)
        .radius(radius)
        .fill(rune_color(fill))
        .key("highlight")
        .animated_changes()
        .matched(format!("highlight-{of}"))
        .matched_in_place()
        .matched_motion(ROWS)
}

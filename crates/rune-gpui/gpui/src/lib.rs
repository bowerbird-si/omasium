//! The part of GPUI's API Omasium's shell is written against, drawn by Rune.
//!
//! The shell's sources compile against this crate unchanged. Layout, text, hit testing, scrolling
//! and drawing are Rune's; the entity model, focus and event bubbling follow GPUI's rules.
// The names, shapes and argument counts are GPUI's.
#![allow(
    clippy::new_ret_no_self,
    clippy::wrong_self_convention,
    clippy::too_many_arguments,
    clippy::type_complexity
)]

mod a11y;
mod app;
mod class;
mod color;
mod elements;
mod events;
mod executor;
mod field;
mod fingers;
mod geometry;
mod hold;
mod host;
pub mod look;
mod platform;
mod shared_string;
mod style;
pub mod surfaces;
mod window;

pub use a11y::A11ySubtreeBuilder;
pub use accesskit;
pub use accesskit::Role;
pub use anyhow::Result;
pub use app::{
    AnyEntity, App, AppContext, AsyncApp, AsyncWindowContext, Context, Entity, EntityId,
    EventEmitter, Focusable, Global, Subscription, WeakEntity,
};
pub use color::*;
pub use elements::*;
pub use events::*;
pub use executor::{BackgroundExecutor, ForegroundExecutor, Task};
pub use field::TextField;
pub use geometry::*;
pub use gpui_macros::IntoElement;
pub use host::{Host, run, run_headless, rune_key};
pub use platform::*;
pub use rune;
pub use shared_string::SharedString;
pub use style::*;
pub use window::*;

pub(crate) use window::{FocusSignal, WindowSignal};

pub mod prelude {
    pub use crate::{
        AppContext as _, Element as _, FluentBuilder as _, InteractiveElement, IntoElement,
        ParentElement, Render, RenderOnce, StatefulInteractiveElement, Styled,
    };
}

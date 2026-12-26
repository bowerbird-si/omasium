//! The part of `gpui-base` Omasium's shell uses: the window root, the input colors and text fields.
pub mod input;

use gpui::{
    AnyView, App, Context, Global, Hsla, IntoElement, ParentElement, Render, Styled, Window, div,
    hsla,
};

pub fn init(cx: &mut App) {
    cx.set_global(Theme::default());
}

#[derive(Clone, Debug)]
pub struct Colors {
    pub foreground: Hsla,
    pub surface: Hsla,
    pub selection: Hsla,
    pub muted_foreground: Hsla,
}
#[derive(Clone, Debug)]
pub struct Tokens {
    pub colors: Colors,
}
#[derive(Clone, Debug)]
pub struct Theme {
    pub tokens: Tokens,
}
impl Default for Theme {
    fn default() -> Self {
        Self {
            tokens: Tokens {
                colors: Colors {
                    foreground: hsla(0.0, 0.0, 0.9, 1.0),
                    surface: hsla(0.0, 0.0, 0.1, 1.0),
                    selection: hsla(0.0, 0.0, 0.3, 1.0),
                    muted_foreground: hsla(0.0, 0.0, 0.6, 1.0),
                },
            },
        }
    }
}
impl Global for Theme {}
impl Theme {
    pub fn global(cx: &App) -> &Self {
        cx.global()
    }
    pub fn global_mut(cx: &mut App) -> &mut Self {
        cx.global_mut()
    }
}

/// What every window draws: its one view.
pub struct Root {
    view: AnyView,
}
impl Root {
    pub fn new(view: impl Into<AnyView>, _: &mut Window, _: &mut Context<Self>) -> Self {
        Self { view: view.into() }
    }
    pub fn view(&self) -> &AnyView {
        &self.view
    }
}
impl Render for Root {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .text_color(Theme::global(cx).tokens.colors.foreground)
            .child(self.view.clone())
    }
}

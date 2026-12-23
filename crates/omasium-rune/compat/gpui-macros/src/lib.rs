//! `#[derive(IntoElement)]` for `RenderOnce` types without generics, which are all the shell has.
use proc_macro::{TokenStream, TokenTree};

#[proc_macro_derive(IntoElement)]
pub fn into_element(input: TokenStream) -> TokenStream {
    let mut tokens = input.into_iter();
    let name = loop {
        match tokens.next() {
            Some(TokenTree::Ident(word))
                if ["struct", "enum"].contains(&word.to_string().as_str()) =>
            {
                break tokens.next().expect("a type has a name");
            }
            Some(_) => {}
            None => panic!("IntoElement needs a struct or an enum"),
        }
    };
    format!(
        "impl ::gpui::IntoElement for {name} {{
            fn into_any_element(self) -> ::gpui::AnyElement {{
                ::gpui::AnyElement::new(::gpui::Component(self))
            }}
        }}"
    )
    .parse()
    .expect("valid tokens")
}

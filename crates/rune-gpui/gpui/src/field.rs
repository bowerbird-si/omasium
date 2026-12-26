//! Text fields: Rune's own, editing what an entity of the app holds.
use std::rc::Rc;

use rune::{El, TextEdit, Tx, text_input};

use crate::color::rune_color;
use crate::elements::{Element, font};
use crate::host::Host;
use crate::window::{Listeners, Node};
use crate::*;

/// The text as Rune edits it, and which of the app's own changes it has.
pub(crate) struct Field {
    edit: TextEdit,
    revision: u64,
}

type OnText = Rc<dyn Fn(String, &mut Window, &mut App)>;
type OnEnter = Rc<dyn Fn(&mut Window, &mut App)>;
/// Everything a text field needs from the entity it edits.
pub struct TextField {
    pub entity: EntityId,
    pub focus: FocusHandle,
    /// The value to show when `revision` changes, and whether all of it is selected then.
    pub text: String,
    pub revision: u64,
    pub select_all: bool,
    pub placeholder: SharedString,
    pub multiline: bool,
    pub label: Option<SharedString>,
    pub placeholder_color: Hsla,
    pub caret_color: Hsla,
    pub on_text: OnText,
    /// Enter, in a field of one line.
    pub on_enter: OnEnter,
}
impl IntoElement for TextField {
    fn into_any_element(self) -> AnyElement {
        AnyElement::new(self)
    }
}
impl Element for TextField {
    fn lower(self: Box<Self>, cx: &mut Lower) -> El {
        let window = cx.window.id();
        let id = self.entity;
        cx.app.drawn_in.insert(id, window);
        cx.push_node(Node {
            parent: Some(cx.node),
            focus: Some(self.focus.clone()),
            tab: Some(self.focus.tab_index),
            context: Some(KeyContext::from(if self.multiline {
                "Textarea"
            } else {
                "Input"
            })),
            on: Rc::new(Listeners::default()),
            occlude: false,
            text_field: true,
            bounds: Default::default(),
        });
        let mut fields = cx.host.fields.borrow_mut();
        let field = fields.entry(id).or_insert_with(|| Field {
            edit: TextEdit::new(String::new()),
            revision: u64::MAX,
        });
        if field.revision != self.revision {
            field.revision = self.revision;
            if field.edit.text != self.text {
                field.edit = TextEdit::new(self.text);
            }
            let end = field.edit.text.len();
            field
                .edit
                .set_selection(if self.select_all { 0 } else { end }, end);
        }
        let (on_text, on_enter) = (self.on_text, self.on_enter);
        let (focus, seen) = (self.focus.clone(), self.focus.clone());
        let mut e = text_input(&field.edit, font(&cx.text))
            .key(focus.key())
            .color(rune_color(cx.text.color))
            .placeholder(
                String::from(self.placeholder),
                rune_color(self.placeholder_color),
            )
            .caret_color(rune_color(self.caret_color))
            .no_focus_ring()
            .w_full()
            .min_w(0.0)
            .on_edit_opt(move |h: &mut Host| h.fields.get_mut().get_mut(&id).map(|f| &mut f.edit))
            .on_input_change(move |h: &mut Host, tx: &mut Tx| {
                let Some(text) = h.fields.get_mut().get(&id).map(|f| f.edit.text.to_string())
                else {
                    return;
                };
                h.event(window, tx, |window, cx| on_text(text, window, cx));
            })
            .on_focus_change(move |h: &mut Host, focused, tx| {
                h.event(window, tx, |window, cx| {
                    if focused {
                        // A click or Rune's own Tab got here first.
                        window.rune_focus = Some(seen.clone());
                        seen.focus(window, cx);
                    } else if window.rune_focus.as_ref() == Some(&seen) {
                        window.rune_focus = None;
                    }
                });
            });
        if self.multiline {
            e = e.h_full().return_inserts_newline(true);
        } else {
            e = e.single_line().on_submit(move |h: &mut Host, tx: &mut Tx| {
                h.event(window, tx, |window, cx| on_enter(window, cx));
            });
        }
        if let Some(label) = self.label {
            e = e.label(String::from(label));
        }
        e
    }
}

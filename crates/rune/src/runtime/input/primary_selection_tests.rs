//! The primary selection against a test clipboard: a field's selection, `Tx`'s requests and a
//! middle click, kept apart from the clipboard.

use crate::{Cx, El, Env, PointerButton, Runtime};

#[derive(Default)]
struct State {
    field: crate::TextEdit,
    heard: Vec<String>,
}

fn view(s: &State, _: &mut Cx<State>) -> El {
    crate::col().size(200.0, 100.0).child(
        crate::text_input(&s.field, crate::TextStyle::new(16.0, 400.0)).key("field").size(200.0, 40.0).on_edit(|s: &mut State| &mut s.field),
    )
}

fn runtime(text: &str) -> (Runtime<State>, crate::clipboard::MemoryClipboard) {
    let board = crate::clipboard::memory();
    let state = State { field: crate::TextEdit::new(text), heard: Vec::new() };
    let mut rt = Runtime::new(state, view, (200.0, 100.0), Env::new(true, 1.0));
    rt.use_clipboard(&board);
    rt.frame(0.0);
    (rt, board)
}

fn read(rt: &mut Runtime<State>) {
    rt.update(|_, tx| tx.read_primary_selection(|s: &mut State, text, _| s.heard.push(text.to_owned())));
    rt.frame(0.0);
    rt.frame(0.0);
}

#[test]
fn a_handler_puts_text_on_the_primary_selection_and_not_the_clipboard() {
    let (mut rt, board) = runtime("");
    rt.update(|_, tx| tx.set_primary_selection("selected in a terminal"));
    rt.frame(0.0);
    assert_eq!(board.primary_selection().as_deref(), Some("selected in a terminal"));
    assert!(board.text().is_none(), "the clipboard never sees it");
}

#[test]
fn a_read_hears_the_primary_selection_once_and_empty_when_it_holds_none() {
    let (mut rt, board) = runtime("");
    read(&mut rt);
    assert_eq!(rt.state.heard, [""]);
    board.set_primary_selection("selected in kitty");
    board.set_text("on the clipboard");
    read(&mut rt);
    assert_eq!(rt.state.heard, ["", "selected in kitty"]);
    assert!(rt.state.field.text.is_empty(), "a read pastes nowhere");
    assert!(rt.edit.clipboard_reads.is_empty() && rt.edit.primary.reads.is_empty());
}

#[test]
fn a_middle_click_in_a_field_pastes_the_primary_selection() {
    let (mut rt, board) = runtime("");
    board.set_primary_selection("selected in kitty");
    board.set_text("on the clipboard");
    rt.button_down(20.0, 20.0, PointerButton::Middle);
    rt.button_up(20.0, 20.0, PointerButton::Middle);
    rt.frame(0.0);
    rt.frame(0.0);
    assert_eq!(rt.state.field.text, "selected in kitty");
}

#[test]
fn a_drag_across_a_field_puts_its_selection_on_the_primary_selection() {
    let (mut rt, board) = runtime("hello");
    rt.pointer_down(1.0, 20.0);
    rt.pointer_move(190.0, 20.0);
    rt.frame(0.0);
    rt.pointer_up(190.0, 20.0);
    rt.frame(0.0);
    assert_eq!(rt.state.field.selected(), "hello");
    assert_eq!(board.primary_selection().as_deref(), Some("hello"));
    assert!(board.text().is_none());
}

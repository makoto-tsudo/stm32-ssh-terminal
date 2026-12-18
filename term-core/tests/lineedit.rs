use heapless::String;
use term_core::lineedit::{Action, LineEditor, Prompt, PromptAction, View, ViewOut};

fn feed(ed: &mut LineEditor, s: &[u8]) -> Vec<Action> {
    s.iter().map(|&b| ed.feed(b)).collect()
}

#[test]
fn typing_and_enter() {
    let mut ed = LineEditor::new();
    assert_eq!(feed(&mut ed, b"ls"), [Action::Echo(b'l'), Action::Echo(b's')]);
    assert_eq!(ed.feed(b'\r'), Action::Submit);
    assert_eq!(ed.take_command().as_str(), "ls");
    assert_eq!(ed.line(), "");
}

#[test]
fn crlf_is_one_enter() {
    let mut ed = LineEditor::new();
    assert_eq!(feed(&mut ed, b"a\r\n"), [Action::Echo(b'a'), Action::Submit, Action::Nothing]);
    ed.take_command();
    assert_eq!(ed.feed(b'\n'), Action::Submit);
}

#[test]
fn backspace_and_kill() {
    let mut ed = LineEditor::new();
    feed(&mut ed, b"abc");
    assert_eq!(ed.feed(0x7f), Action::Erase);
    assert_eq!(ed.line(), "ab");
    assert_eq!(ed.feed(0x15), Action::Redraw);
    assert_eq!(ed.line(), "");
    assert_eq!(ed.feed(0x08), Action::Nothing);
}

#[test]
fn ctrl_keys() {
    let mut ed = LineEditor::new();
    feed(&mut ed, b"x");
    assert_eq!(ed.feed(0x04), Action::Nothing); // not empty
    assert_eq!(ed.feed(0x03), Action::Cancel);
    assert_eq!(ed.line(), "");
    assert_eq!(ed.feed(0x04), Action::Logout);
    assert_eq!(ed.feed(0x0c), Action::ClearScreen);
}

#[test]
fn history_navigation() {
    let mut ed = LineEditor::new();
    for cmd in [&b"one\r"[..], b"two\r", b"two\r", b"  \r"] {
        feed(&mut ed, cmd);
        ed.take_command();
    }
    assert_eq!(feed(&mut ed, b"\x1b[A"), [Action::Nothing, Action::Nothing, Action::Redraw]);
    assert_eq!(ed.line(), "two"); // duplicate and blank lines not recorded
    feed(&mut ed, b"\x1b[A");
    assert_eq!(ed.line(), "one");
    assert_eq!(*feed(&mut ed, b"\x1b[A").last().unwrap(), Action::Nothing); // top
    feed(&mut ed, b"\x1bOB");
    assert_eq!(ed.line(), "two");
    feed(&mut ed, b"\x1b[B");
    assert_eq!(ed.line(), "");
    assert_eq!(*feed(&mut ed, b"\x1b[B").last().unwrap(), Action::Nothing);
    // Other sequences are swallowed.
    assert_eq!(feed(&mut ed, b"\x1b[3~"), [Action::Nothing; 4]);
    assert_eq!(ed.line(), "");
}

#[test]
fn history_is_bounded() {
    let mut ed = LineEditor::new();
    for i in 0..20 {
        feed(&mut ed, format!("c{i}\r").as_bytes());
        ed.take_command();
    }
    for _ in 0..20 {
        feed(&mut ed, b"\x1b[A");
    }
    assert_eq!(ed.line(), "c12");
}

#[test]
fn full_line_rings_bell() {
    let mut ed = LineEditor::new();
    for _ in 0..128 {
        assert!(matches!(ed.feed(b'x'), Action::Echo(_)));
    }
    assert_eq!(ed.feed(b'x'), Action::Bell);
}

#[test]
fn prompt_keys() {
    let mut p = Prompt::<4>::new();
    assert_eq!(p.feed(b'a'), PromptAction::Echo(b'a'));
    assert_eq!(p.feed(0x7f), PromptAction::Erase);
    assert_eq!(p.feed(0x7f), PromptAction::Nothing);
    for b in *b"abcd" {
        p.feed(b);
    }
    assert!(!p.too_long());
    assert_eq!(p.feed(b'e'), PromptAction::Nothing);
    assert!(p.too_long());
    assert_eq!(p.feed(0x7f), PromptAction::Nothing); // past the limit: keep text
    assert_eq!(p.line_mut().as_str(), "abcd");
    assert_eq!(p.feed(0x01), PromptAction::Nothing);
    assert_eq!(p.feed(b'\n'), PromptAction::Done);
    assert_eq!(p.feed(0x03), PromptAction::Cancel);
    assert_eq!(p.feed(0x04), PromptAction::Cancel);
}

#[test]
fn prompt_ignores_escape_sequences() {
    let mut p = Prompt::<16>::new();
    for b in *b"a\x1b[Ab\x1bOAc\x1b[3~d\x1b[15~e" {
        p.feed(b);
    }
    assert_eq!(p.take().as_str(), "abcde");
}

fn put(v: &mut View, s: &str) -> String<512> {
    let mut out = ViewOut::new();
    v.put(s, &mut out);
    out
}

#[test]
fn view_breaks_rows_itself() {
    let mut v = View::new(4);
    assert_eq!(put(&mut v, "abcd").as_str(), "abcd"); // pending, no break yet
    assert_eq!(put(&mut v, "e").as_str(), "\r\ne");
}

#[test]
fn view_erase_across_rows() {
    let mut v = View::new(4);
    put(&mut v, "abcde");
    let mut out = ViewOut::new();
    v.erase(&mut out); // 'e' at the start of row 2
    assert_eq!(out.as_str(), "\x08 \x08");
    out.clear();
    v.erase(&mut out); // 'd' at the end of row 1, cursor at row 2 col 0
    assert_eq!(out.as_str(), "\x1b[A\x1b[4G \x1b[4G");
    out.clear();
    v.erase(&mut out);
    assert_eq!(out.as_str(), "\x08 \x08");
    // Typing again fills the same cells.
    assert_eq!(put(&mut v, "CD").as_str(), "CD");
    out.clear();
    v.erase(&mut out); // pending wrap on the last cell
    assert_eq!(out.as_str(), " \x1b[4G");
    assert_eq!(put(&mut v, "D").as_str(), "D");
}

#[test]
fn view_rewind_goes_to_prompt_start() {
    let mut v = View::new(4);
    put(&mut v, "abcdefghi");
    let mut out = ViewOut::new();
    v.rewind(&mut out);
    assert_eq!(out.as_str(), "\r\x1b[2A\x1b[J");
    put(&mut v, "abcd");
    out.clear();
    v.rewind(&mut out); // pending wrap: still on row 0
    assert_eq!(out.as_str(), "\r\x1b[J");
}

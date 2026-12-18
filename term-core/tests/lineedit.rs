use heapless::String;
use term_core::lineedit::{Action, LineEditor, PromptAction, prompt_feed};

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
    let mut l: String<4> = String::new();
    assert_eq!(prompt_feed(&mut l, b'a'), PromptAction::Echo(b'a'));
    assert_eq!(prompt_feed(&mut l, 0x7f), PromptAction::Erase);
    assert_eq!(prompt_feed(&mut l, 0x7f), PromptAction::Nothing);
    for b in *b"abcde" {
        prompt_feed(&mut l, b);
    }
    assert_eq!(l.as_str(), "abcd");
    assert_eq!(prompt_feed(&mut l, 0x01), PromptAction::Nothing);
    assert_eq!(prompt_feed(&mut l, b'\n'), PromptAction::Done);
    assert_eq!(prompt_feed(&mut l, 0x03), PromptAction::Cancel);
    assert_eq!(prompt_feed(&mut l, 0x04), PromptAction::Cancel);
}

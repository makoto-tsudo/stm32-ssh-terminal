use heapless::String;
use term_core::lineedit::{Action, LineEditor, Prompt, PromptAction, View, ViewOut, find_cpr};
use term_core::vt::Vt;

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
    assert_eq!(out.as_str(), "\x1b[4G \x1b[4G");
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

/// Drive a real terminal emulator with the view's output and check that
/// the screen matches what the view believes.
#[test]
fn view_on_emulated_terminal() {
    let cols = term_core::vt::COLS;
    let mut vt = Vt::new();
    let mut v = View::new(cols);
    let mut out = ViewOut::new();
    let line = "x".repeat(cols - 1) + "y"; // exactly one row: pending wrap
    v.put(&line, &mut out);
    vt.feed(out.as_bytes());
    out.clear();
    v.erase(&mut out); // remove 'y' on the last cell
    v.put("Z", &mut out);
    vt.feed(out.as_bytes());
    assert_eq!(vt.cell(0, cols - 1).ch, b'Z' as u16);
    assert_eq!(vt.cell(1, 0).ch, b' ' as u16);
    // One more character goes to the next row.
    out.clear();
    v.put("W", &mut out);
    vt.feed(out.as_bytes());
    assert_eq!(vt.cell(1, 0).ch, b'W' as u16);
    // Erase back across the row boundary and rewind to the start.
    out.clear();
    v.erase(&mut out);
    v.erase(&mut out);
    vt.feed(out.as_bytes());
    assert_eq!(vt.cell(0, cols - 1).ch, b' ' as u16);
    assert_eq!((vt.cursor_x, vt.cursor_y), (cols - 1, 0));
    out.clear();
    v.rewind(&mut out);
    vt.feed(out.as_bytes());
    assert_eq!((vt.cursor_x, vt.cursor_y), (0, 0));
}

#[test]
fn cursor_position_report_is_found() {
    let any = |_| true;
    let (r, col) = find_cpr(b"ab\x1b[24;132Rcd", any).unwrap();
    assert_eq!((r, col), (2..11, 132));
    assert_eq!(find_cpr(b"\x1b[A\x1b[5;R", any), None);
    assert_eq!(find_cpr(b"\x1b[1;80", any), None); // incomplete
    // Shift+F3 before the real report is skipped, not taken.
    let wide = |c| c >= 20;
    let (r, col) = find_cpr(b"\x1b[1;2R\x1b[3;120R", wide).unwrap();
    assert_eq!((r, col), (6..14, 120));
}

#[test]
fn prompt_reports_non_ascii() {
    let mut p = Prompt::<16>::new();
    for b in "p\u{e4}ss".bytes() {
        p.feed(b);
    }
    assert!(p.non_ascii() && !p.too_long());
    // Which character a Backspace means is unknown: nothing is erased.
    assert_eq!(p.feed(0x7f), PromptAction::Nothing);
    let mut p = Prompt::<16>::new();
    p.feed(b'a');
    assert!(!p.non_ascii());
}

#[test]
fn alt_arrow_is_not_typed() {
    let mut ed = LineEditor::new();
    feed(&mut ed, b"ls\r");
    ed.take_command();
    assert_eq!(feed(&mut ed, b"\x1b\x1b[A").last(), Some(&Action::Redraw));
    assert_eq!(ed.line(), "ls");
    let mut p = Prompt::<16>::new();
    for b in b"\x1b\x1b[Aok" {
        p.feed(*b);
    }
    assert_eq!(p.take().as_str(), "ok");
}

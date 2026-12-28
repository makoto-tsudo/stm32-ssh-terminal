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
    assert_eq!(feed(&mut ed, b"\x1b[5~"), [Action::Nothing; 4]);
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
    assert_eq!(find_cpr(b"ab\x1b[24;132Rcd", any), Some((2..11, 24, 132)));
    assert_eq!(find_cpr(b"\x1b[A\x1b[5;R", any), None);
    assert_eq!(find_cpr(b"\x1b[1;80", any), None); // incomplete
    // Shift+F3 before the real report is skipped, not taken.
    let wide = |c| c >= 20;
    assert_eq!(find_cpr(b"\x1b[1;2R\x1b[3;120R", wide), Some((6..14, 3, 120)));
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

#[test]
fn cursor_keys_edit_the_middle() {
    let last = |ed: &mut LineEditor, s: &[u8]| *feed(ed, s).last().unwrap();
    let mut ed = LineEditor::new();
    assert_eq!(last(&mut ed, b"\x1b[D"), Action::Nothing); // empty line
    assert_eq!(last(&mut ed, b"\x1b[3~"), Action::Nothing);
    feed(&mut ed, b"abd");
    assert_eq!(last(&mut ed, b"\x1b[C"), Action::Nothing); // at the end
    assert_eq!(last(&mut ed, b"\x1b[3~"), Action::Nothing);
    assert_eq!(last(&mut ed, b"\x1b[D"), Action::Move(-1));
    assert_eq!(ed.feed(b'c'), Action::Echo(b'c'));
    assert_eq!((ed.line(), ed.tail()), ("abcd", "d"));
    assert_eq!(ed.feed(0x7f), Action::Erase);
    assert_eq!((ed.line(), ed.tail()), ("abd", "d"));
    // Home and End, in every form.
    for (home, end) in [
        (&b"\x1b[H"[..], &b"\x1b[F"[..]),
        (b"\x1bOH", b"\x1bOF"),
        (b"\x1b[1~", b"\x1b[4~"),
        (b"\x1b[7~", b"\x1b[8~"),
        (b"\x01", b"\x05"),
    ] {
        feed(&mut ed, home);
        assert_eq!(ed.tail(), "abd");
        assert_eq!(last(&mut ed, end), Action::Move(3));
    }
    feed(&mut ed, b"\x01");
    assert_eq!(ed.feed(0x7f), Action::Nothing); // nothing to the left
    assert_eq!(last(&mut ed, b"\x1b[3~"), Action::Delete);
    assert_eq!(ed.line(), "bd");
    // Function keys are not Home or Delete.
    assert_eq!(last(&mut ed, b"\x1b[15~"), Action::Nothing);
    // Enter takes the whole line, wherever the cursor is; the history
    // comes back with the cursor at its end.
    assert_eq!(ed.feed(b'\r'), Action::Submit);
    assert_eq!(ed.take_command().as_str(), "bd");
    feed(&mut ed, b"\x1b[A!");
    assert_eq!(ed.line(), "bd!");
}

#[test]
fn full_line_can_be_edited() {
    let mut ed = LineEditor::new();
    feed(&mut ed, &[b'x'; 128]);
    feed(&mut ed, b"\x01");
    assert_eq!(ed.feed(b'y'), Action::Bell);
    feed(&mut ed, b"\x1b[3~y");
    assert_eq!(ed.line(), format!("y{}", "x".repeat(127)));
}

/// Random editing on the emulated terminal, at the bottom of the screen
/// and with prompts of every length around the row width: the screen must
/// always show prompt + line, with the cursor in the right place.
#[test]
fn edited_line_on_emulated_terminal() {
    use term_core::vt::{COLS, ROWS};
    let keys: [&[u8]; 12] = [
        b"a", b"b", b"c", b"d", b"\x7f", b"\x7f", b"\x1b[3~", b"\x1b[D", b"\x1b[D", b"\x1b[C", b"\x01", b"\x05",
    ];
    let mut seed = 1u32;
    for prompt_len in COLS - 12..COLS + 4 {
        let prompt = "p".repeat(prompt_len);
        let mut vt = Vt::new();
        vt.feed(format!("\x1b[{ROWS};1H").as_bytes());
        let (mut ed, mut view, mut out) = (LineEditor::new(), View::new(COLS), ViewOut::new());
        view.start();
        view.put(&prompt, &mut out);
        // The row of the prompt moves up when the line needs a new row.
        let mut rows = prompt_len.div_ceil(COLS);
        for _ in 0..600 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            for &b in keys[(seed >> 16) as usize % keys.len()] {
                let action = ed.feed(b);
                view.show(action, &ed, &mut out);
            }
            vt.feed(out.as_bytes());
            out.clear();
            let text = format!("{prompt}{}", ed.line());
            rows = rows.max(text.len().div_ceil(COLS));
            let shown: String<1024> = (ROWS - rows..ROWS)
                .flat_map(|r| (0..COLS).map(move |c| (r, c)))
                .map(|(r, c)| char::from(vt.cell(r, c).ch as u8))
                .collect();
            assert_eq!(shown.trim_end(), text);
            let at = text.len() - ed.tail().len();
            let cursor = (vt.cursor_y + rows - ROWS) * COLS + vt.cursor_x;
            // After a full row, the end of that row is right as well.
            let row_end = ed.tail().is_empty() && at % COLS == 0 && cursor + 1 == at;
            assert!(cursor == at || row_end, "cursor at {cursor}, not {at}");
        }
        view.go_to_end(&mut out);
        view.rewind(&mut out);
        vt.feed(out.as_bytes());
        assert_eq!((vt.cursor_y, vt.cursor_x), (ROWS - rows, 0));
    }
}

#[test]
fn prompt_take_leaves_nothing_behind() {
    let mut p = Prompt::<8>::new();
    for &b in b"secret\x7f" {
        p.feed(b);
    }
    assert_eq!(p.take().as_str(), "secre");
    assert!(p.line_mut().is_empty());
    // The erased character and the taken text are overwritten, too.
    let buf = p.line_mut().as_ptr();
    // SAFETY: the buffer is 8 bytes long, and `wipe` has written them all.
    let bytes = unsafe { core::slice::from_raw_parts(buf, 8) };
    assert_eq!(bytes, [0u8; 8]);
    p.feed(b'a');
    assert_eq!(p.take().as_str(), "a");
}

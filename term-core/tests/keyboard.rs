use term_core::keyboard::{KeyboardState, Layout, Out};

fn keys(st: &mut KeyboardState, l: Layout, app: bool, m: u8, k: u8) -> Vec<u8> {
    let mut o = Out::new();
    st.report(&[m, 0, k, 0, 0, 0, 0, 0], l, app, &mut o);
    let mut o2 = Out::new();
    st.report(&[0; 8], l, app, &mut o2);
    o.to_vec()
}

#[test]
fn layouts_and_modifiers() {
    let mut st = KeyboardState::new();
    assert_eq!(keys(&mut st, Layout::Us, false, 0, 0x04), b"a");
    assert_eq!(keys(&mut st, Layout::Us, false, 0x02, 0x1F), b"@");
    assert_eq!(keys(&mut st, Layout::Jis, false, 0x02, 0x1F), b"\"");
    assert_eq!(keys(&mut st, Layout::Jis, false, 0, 0x2F), b"@");
    assert_eq!(keys(&mut st, Layout::Jis, false, 0x01, 0x06), [3]);
    assert_eq!(keys(&mut st, Layout::Jis, false, 0x01, 0x32), [0x1d]);
    assert_eq!(keys(&mut st, Layout::Us, false, 0x01, 0x30), [0x1d]);
    assert_eq!(keys(&mut st, Layout::Us, false, 0x04, 0x1B), b"\x1bx");
}

#[test]
fn cursor_keys_follow_decckm() {
    let mut st = KeyboardState::new();
    assert_eq!(keys(&mut st, Layout::Us, false, 0, 0x52), b"\x1b[A");
    assert_eq!(keys(&mut st, Layout::Us, true, 0, 0x52), b"\x1bOA");
}

#[test]
fn caps_lock_toggles() {
    let mut st = KeyboardState::new();
    keys(&mut st, Layout::Us, false, 0, 0x39);
    assert_eq!(keys(&mut st, Layout::Us, false, 0, 0x04), b"A");
    keys(&mut st, Layout::Us, false, 0, 0x39);
    assert_eq!(keys(&mut st, Layout::Us, false, 0, 0x04), b"a");
}

#[test]
fn auto_repeat() {
    let mut st = KeyboardState::new();
    let mut o = Out::new();
    st.report(&[0, 0, 0x05, 0, 0, 0, 0, 0], Layout::Us, false, &mut o);
    let mut r = Out::new();
    st.repeat(Layout::Us, false, &mut r);
    assert_eq!((o.as_slice(), r.as_slice()), (&b"b"[..], &b"b"[..]));
    assert!(st.is_repeating());
    let mut o = Out::new();
    st.report(&[0, 0, 0x05, 0x06, 0, 0, 0, 0], Layout::Us, false, &mut o);
    assert_eq!(o.as_slice(), b"c");
    let mut o = Out::new();
    st.report(&[0; 8], Layout::Us, false, &mut o);
    assert!(!st.is_repeating());
}

#[test]
fn lost_release_report() {
    let mut st = KeyboardState::new();
    let b = [0, 0, 0x05, 0, 0, 0, 0, 0];
    st.report(&b, Layout::Us, false, &mut Out::new());
    assert!(st.is_repeating());
    st.report_lost();
    assert!(!st.is_repeating());
    // The same key pressed again is a new press.
    let mut o = Out::new();
    st.report(&b, Layout::Us, false, &mut o);
    assert_eq!(o.as_slice(), b"b");
    assert!(st.is_repeating());
}

#[test]
fn ctrl_slash_is_undo() {
    for layout in [Layout::Us, Layout::Jis] {
        let mut st = KeyboardState::new();
        assert_eq!(keys(&mut st, layout, false, 0x01, 0x38), [0x1f]);
        assert_eq!(keys(&mut st, layout, false, 0, 0x38), b"/");
        // Ctrl+Shift: "?", as before.
        assert_eq!(keys(&mut st, layout, false, 0x03, 0x38), [0x7f]);
    }
}

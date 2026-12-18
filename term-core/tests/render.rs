use term_core::render::{Op, plan, runs, with_wide_partners};
use term_core::vt::Vt;

#[derive(Debug, PartialEq)]
enum O {
    Wide(usize, Option<u16>, u8, u8),
    Narrow(usize, u16),
    Text(usize, String, u8, u8),
}

fn ops(vt: &Vt, row: usize, from: usize, to: usize, inverse: bool) -> Vec<O> {
    let mut v = Vec::new();
    plan(vt, row, from, to, inverse, |c| c < 0x100, |op| {
        v.push(match op {
            Op::Wide { col, ch, fg, bg } => O::Wide(col, ch, fg, bg),
            Op::Narrow { col, ch, .. } => O::Narrow(col, ch),
            Op::Text { col, text, fg, bg } => O::Text(col, String::from_utf8(text.to_vec()).unwrap(), fg, bg),
        })
    });
    v
}

#[test]
fn run_splitting() {
    assert_eq!(runs(0).count(), 0);
    assert_eq!(runs(0b1110_0110).collect::<Vec<_>>(), [(1, 3), (5, 8)]);
    assert_eq!(runs(u128::MAX).collect::<Vec<_>>(), [(0, 100)]);
}

#[test]
fn partners_added() {
    let mut vt = Vt::new();
    vt.feed("aあb".as_bytes());
    assert_eq!(with_wide_partners(&vt, 0, 0b0010), 0b0110);
    assert_eq!(with_wide_partners(&vt, 0, 0b0100), 0b0110);
    assert_eq!(with_wide_partners(&vt, 0, 0b1001), 0b1001);
}

#[test]
fn groups_by_kind_and_colour() {
    let mut vt = Vt::new();
    vt.feed("ab\x1b[31mcd\x1b[0mあ─e".as_bytes());
    assert_eq!(
        ops(&vt, 0, 0, 8, false),
        [
            O::Text(0, "ab".into(), 7, 0),
            O::Text(2, "cd".into(), 1, 0),
            O::Wide(4, Some(0x3042), 7, 0),
            O::Narrow(6, 0x2500),
            O::Text(7, "e".into(), 7, 0),
        ]
    );
}

#[test]
fn range_widened_around_wide_chars_and_inverse() {
    let mut vt = Vt::new();
    vt.feed("aあb".as_bytes());
    // Starting on the right half, ending on the left half of a wide char.
    assert_eq!(ops(&vt, 0, 2, 3, false), [O::Wide(1, Some(0x3042), 7, 0)]);
    assert_eq!(ops(&vt, 0, 0, 2, true), [O::Text(0, "a".into(), 0, 7), O::Wide(1, Some(0x3042), 0, 7)]);
}

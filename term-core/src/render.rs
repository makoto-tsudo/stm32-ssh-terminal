//! Draw planning for a character-cell display: which cells to redraw and
//! how (font glyph, controller text, ...). The display driver only has to
//! execute the resulting `Op`s (src/local.rs).

use crate::vt::{COLS, NARROW, Vt, WIDE_L, WIDE_R};

/// One drawing operation on a logical row. Colours are palette indices.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op<'a> {
    /// Wide character at `col` (two cells); `ch` is None for an orphaned
    /// right half (draw a placeholder).
    Wide { col: usize, ch: Option<u16>, fg: u8, bg: u8 },
    /// Narrow character that the text generator cannot draw.
    Narrow { col: usize, ch: u16, fg: u8, bg: u8 },
    /// Run of Latin-1 characters with the same colours, drawn as text.
    Text { col: usize, text: &'a [u8], fg: u8, bg: u8 },
}

/// Add the other half of every wide character touched by `bits`.
pub fn with_wide_partners(vt: &Vt, row: usize, mut bits: u128) -> u128 {
    let mut scan = bits;
    while scan != 0 {
        let c = scan.trailing_zeros() as usize;
        scan &= scan - 1;
        match vt.cell(row, c).width {
            WIDE_L if c + 1 < COLS => bits |= 1 << (c + 1),
            WIDE_R if c > 0 => bits |= 1 << (c - 1),
            _ => {}
        }
    }
    bits
}

/// Runs of set bits as half-open column ranges `[start, end)`. Bits beyond
/// the last column are ignored.
pub fn runs(bits: u128) -> impl Iterator<Item = (usize, usize)> {
    let mut bits = bits & ((1u128 << COLS) - 1);
    core::iter::from_fn(move || {
        if bits == 0 {
            return None;
        }
        let start = bits.trailing_zeros() as usize;
        let run = (!(bits >> start)).trailing_zeros() as usize;
        let end = (start + run).min(COLS);
        bits &= !(((1u128 << (end - start)) - 1) << start);
        Some((start, end))
    })
}

/// Plan drawing cells `[from, to)` of `row`. `text_ok(ch)` says whether a
/// narrow character can go through the text path. With `inverse`, fg and bg
/// are swapped (cursor block). The range is widened so that it never starts
/// or ends inside a wide character.
pub fn plan(
    vt: &Vt,
    row: usize,
    from: usize,
    to: usize,
    inverse: bool,
    text_ok: impl Fn(u16) -> bool,
    mut emit: impl FnMut(Op<'_>),
) {
    let mut col = if from > 0 && vt.cell(row, from).width == WIDE_R { from - 1 } else { from };
    let to = if to < COLS && to > 0 && vt.cell(row, to - 1).width == WIDE_L { to + 1 } else { to };
    let colours = |fg: u8, bg: u8| if inverse { (bg, fg) } else { (fg, bg) };
    while col < to {
        let first = vt.cell(row, col);
        let (fg, bg) = colours(first.fg, first.bg);
        if first.width != NARROW {
            // WIDE_R here only if its left half is missing (should not happen).
            let ch = (first.width == WIDE_L).then_some(first.ch);
            emit(Op::Wide { col, ch, fg, bg });
            col += 2;
            continue;
        }
        if !text_ok(first.ch) {
            emit(Op::Narrow { col, ch: first.ch, fg, bg });
            col += 1;
            continue;
        }
        let mut text = [0u8; COLS];
        let mut n = 0;
        while col + n < to {
            let c = vt.cell(row, col + n);
            if c.width != NARROW || !text_ok(c.ch) || c.fg != first.fg || c.bg != first.bg {
                break;
            }
            text[n] = c.ch as u8;
            n += 1;
        }
        emit(Op::Text { col, text: &text[..n], fg, bg });
        col += n;
    }
}

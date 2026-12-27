//! Bitmap font for the LCD terminal, looked up by Unicode code point:
//! 16x16 full-width glyphs (Japanese) and 8x16 half-width glyphs
//! (half-width katakana, line drawing, symbols, Latin-1).
//!
//! Binary format (little endian), produced by tools/mkfont.py:
//!   magic   b"JF16"
//!   nwide   u16
//!   nnarrow u16                      (0 in older files: no narrow table)
//!   codes   [u16; nwide]             BMP code points, strictly ascending
//!   glyphs  [[u8; 32]; nwide]        16 rows x 2 bytes, MSB = leftmost pixel
//!   ncodes  [u16; nnarrow]           strictly ascending
//!   nglyphs [[u8; 16]; nnarrow]      16 rows x 1 byte
//!
//! The font is embedded at build time from fonts/jfont16.bin (see build.rs);
//! without that file the font is empty (wide characters show as boxes,
//! narrow ones fall back to ASCII approximations).

pub const WIDE_BYTES: usize = 32;
pub const NARROW_BYTES: usize = 16;
const HEADER: usize = 8;

pub type Glyph = [u8; WIDE_BYTES];
pub type NarrowGlyph = [u8; NARROW_BYTES];

#[derive(Clone, Copy)]
struct Table<'a> {
    codes: &'a [u8],
    glyphs: &'a [u8],
    size: usize,
}

impl<'a> Table<'a> {
    const EMPTY: Self = Self { codes: &[], glyphs: &[], size: 0 };

    /// Split a table of `count` entries off the front of `data`.
    fn take(data: &'a [u8], count: usize, size: usize) -> Option<(Self, &'a [u8])> {
        let codes_end = count * 2;
        let end = codes_end + count * size;
        if data.len() < end {
            return None;
        }
        Some((Self { codes: &data[..codes_end], glyphs: &data[codes_end..end], size }, &data[end..]))
    }

    fn len(&self) -> usize {
        self.codes.len() / 2
    }

    fn find(&self, cp: u16) -> Option<&'a [u8]> {
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            let code = u16::from_le_bytes([self.codes[mid * 2], self.codes[mid * 2 + 1]]);
            match code.cmp(&cp) {
                core::cmp::Ordering::Less => lo = mid + 1,
                core::cmp::Ordering::Greater => hi = mid,
                core::cmp::Ordering::Equal => return Some(&self.glyphs[mid * self.size..(mid + 1) * self.size]),
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
pub struct Font<'a> {
    wide: Table<'a>,
    narrow: Table<'a>,
}

impl<'a> Font<'a> {
    /// Parse a font image; None if it is malformed (treated as no font).
    pub fn new(data: &'a [u8]) -> Option<Self> {
        if data.len() < HEADER || &data[..4] != b"JF16" {
            return None;
        }
        let nwide = usize::from(u16::from_le_bytes([data[4], data[5]]));
        let nnarrow = usize::from(u16::from_le_bytes([data[6], data[7]]));
        let (wide, rest) = Table::take(&data[HEADER..], nwide, WIDE_BYTES)?;
        let (narrow, _) = Table::take(rest, nnarrow, NARROW_BYTES)?;
        Some(Self { wide, narrow })
    }

    pub const fn empty() -> Self {
        Self { wide: Table::EMPTY, narrow: Table::EMPTY }
    }

    pub fn wide_len(&self) -> usize {
        self.wide.len()
    }

    pub fn narrow_len(&self) -> usize {
        self.narrow.len()
    }

    pub fn glyph(&self, cp: u16) -> Option<&'a Glyph> {
        self.wide.find(cp).and_then(|g| g.try_into().ok())
    }

    pub fn narrow(&self, cp: u16) -> Option<&'a NarrowGlyph> {
        self.narrow.find(cp).and_then(|g| g.try_into().ok())
    }

    /// Narrow glyph for `cp`, or for a similar character when the font has
    /// none (heavy / double / rounded box drawing -> light lines).
    pub fn narrow_or_similar(&self, cp: u16) -> Option<&'a NarrowGlyph> {
        self.narrow(cp).or_else(|| similar(cp).and_then(|s| self.narrow(s)))
    }
}

/// Light box-drawing character with the same shape as `cp`.
pub fn similar(cp: u16) -> Option<u16> {
    Some(match cp {
        0x2500 | 0x2501 | 0x2504 | 0x2505 | 0x2508 | 0x2509 | 0x254C | 0x254D | 0x2550 | 0x2574 | 0x2576
        | 0x2578 | 0x257A | 0x257C | 0x257E => 0x2500,
        0x2502 | 0x2503 | 0x2506 | 0x2507 | 0x250A | 0x250B | 0x254E | 0x254F | 0x2551 | 0x2575 | 0x2577
        | 0x2579 | 0x257B | 0x257D | 0x257F => 0x2502,
        0x250C..=0x250F | 0x2552..=0x2554 | 0x256D => 0x250C,
        0x2510..=0x2513 | 0x2555..=0x2557 | 0x256E => 0x2510,
        0x2514..=0x2517 | 0x2558..=0x255A | 0x2570 => 0x2514,
        0x2518..=0x251B | 0x255B..=0x255D | 0x256F => 0x2518,
        0x251C..=0x2523 | 0x255E..=0x2560 => 0x251C,
        0x2524..=0x252B | 0x2561..=0x2563 => 0x2524,
        0x252C..=0x2533 | 0x2564..=0x2566 => 0x252C,
        0x2534..=0x253B | 0x2567..=0x2569 => 0x2534,
        0x253C..=0x254B | 0x256A..=0x256C => 0x253C,
        0x2591..=0x2593 => 0x2592,
        _ => return None,
    })
}

/// ASCII stand-in for a narrow character with no glyph.
pub fn ascii_approx(cp: u16) -> u8 {
    match similar(cp).unwrap_or(cp) {
        0x2500 => b'-',
        0x2502 => b'|',
        0x250C..=0x253C => b'+',
        0x2580..=0x259F | 0x25C6 => b'#',
        // Spaces of other widths.
        0x2000..=0x200A | 0x202F | 0x205F => b' ',
        // Dashes (‐ ‑ ‒ – — ―) and the minus sign.
        0x2010..=0x2015 | 0x2212 => b'-',
        0x2018 | 0x2019 | 0x2032 => b'\'',
        0x201C | 0x201D | 0x2033 => b'"',
        0x2025 | 0x2026 => b'.',
        0x2264 | 0x2266 => b'<',
        0x2265 | 0x2267 => b'>',
        0x2260 => b'#',
        0x2248 | 0x223C => b'~',
        0x2252 | 0x2261 => b'=',
        0x23BA..=0x23BD => b'-',
        // Arrows, triangles and prompt marks: ← ⇐ ◀ ◁ ◂ ◄ ‹ ❮ and so on.
        0x2190 | 0x21D0 | 0x25C0 | 0x25C1 | 0x25C2 | 0x25C4 | 0x2039 | 0x276E => b'<',
        0x2192 | 0x21D2 | 0x25B6 | 0x25B7 | 0x25B8 | 0x25BA | 0x203A | 0x276F | 0x279C | 0x2023 => b'>',
        0x2191 | 0x21D1 | 0x25B2..=0x25B4 => b'^',
        0x2193 | 0x21D3 | 0x25BC..=0x25BE => b'v',
        // Bullets, ● ※ and stars; ○ ◎ ◯; ■ □ ▪ ▫ ◇.
        0x2022 | 0x2219 | 0x25CF | 0x203B | 0x2605 | 0x2606 | 0x2731..=0x273D => b'*',
        0x25CB | 0x25CE | 0x25E6 | 0x25EF => b'o',
        0x25A0 | 0x25A1 | 0x25AA | 0x25AB | 0x25C7 => b'#',
        // Check marks and crosses.
        0x2713 | 0x2714 => b'v',
        0x2715..=0x2718 => b'x',
        // ① to ⑨
        0x2460..=0x2468 => b'1' + (cp - 0x2460) as u8,
        // Roman numerals of one letter: Ⅰ Ⅴ Ⅹ ⅰ ⅴ ⅹ
        0x2160 => b'I',
        0x2164 => b'V',
        0x2169 => b'X',
        0x2170 => b'i',
        0x2174 => b'v',
        0x2179 => b'x',
        0x2020 => b'+',
        0x2103 => b'C',
        0x20AC => b'E',
        // α β γ δ ε λ μ σ ω
        0x03B1 => b'a',
        0x03B2 => b'b',
        0x03B3 => b'g',
        0x03B4 => b'd',
        0x03B5 => b'e',
        0x03BB => b'l',
        0x03BC => b'u',
        0x03C3 => b's',
        0x03C9 => b'w',
        _ => b'?',
    }
}

/// Box drawn for wide characters missing from the font.
pub const TOFU: Glyph = {
    let mut g = [0u8; WIDE_BYTES];
    let mut row = 1;
    while row < 15 {
        let bits: u16 = if row == 1 || row == 14 { 0x7FFE } else { 0x4002 };
        g[row * 2] = (bits >> 8) as u8;
        g[row * 2 + 1] = bits as u8;
        row += 1;
    }
    g
};

//! VT100 / xterm subset terminal emulator (no_std, hardware independent).
//!
//! Keeps a model of the screen (character + colours per cell) with per-row
//! dirty bitmaps. A renderer (render.rs + src/local.rs) draws dirty cells and applies
//! full-screen scrolls through the display's hardware scroll.
//!
//! Narrow characters are stored as BMP code points: Latin-1 is drawn from
//! the RA8875 CGROM, others (half-width katakana, box drawing, ...) from the
//! 8x16 font, or as an ASCII approximation when the font lacks them.
//! Wide (East Asian full-width) characters occupy two cells: a `WIDE_L`
//! cell holding the code point and a `WIDE_R` continuation cell. The
//! renderer draws them from a bitmap font (jfont.rs).

use heapless::Vec;

pub const COLS: usize = 100;
pub const ROWS: usize = 30;

pub const DEFAULT_FG: u8 = 7;
pub const DEFAULT_BG: u8 = 0;

/// `Cell::width` values.
pub const NARROW: u8 = 0;
pub const WIDE_L: u8 = 1;
pub const WIDE_R: u8 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cell {
    /// BMP code point for NARROW and WIDE_L (U+FFFD for wide characters
    /// beyond the BMP), unused (space) for WIDE_R.
    pub ch: u16,
    pub fg: u8, // palette index 0..15
    pub bg: u8,
    pub width: u8,
}

impl Cell {
    const fn blank(bg: u8) -> Self {
        Self { ch: b' ' as u16, fg: DEFAULT_FG, bg, width: NARROW }
    }
}

#[derive(Clone, Copy)]
struct Pen {
    fg: u8,
    bg: u8,
    bold: bool,
    reverse: bool,
}

impl Pen {
    const DEFAULT: Self = Self { fg: DEFAULT_FG, bg: DEFAULT_BG, bold: false, reverse: false };

    fn cell(&self, ch: u16, width: u8) -> Cell {
        let mut fg = self.fg;
        if self.bold && fg < 8 {
            fg += 8;
        }
        let (fg, bg) = if self.reverse { (self.bg, fg) } else { (fg, self.bg) };
        Cell { ch, fg, bg, width }
    }
}

#[derive(Clone, Copy)]
struct Saved {
    x: usize,
    y: usize,
    pen: Pen,
    charsets: Charsets,
}

impl Saved {
    const HOME: Self = Self { x: 0, y: 0, pen: Pen::DEFAULT, charsets: Charsets::ASCII };
}

/// Character sets: G0 and G1 are ASCII or line drawing, and SO selects G1.
#[derive(Clone, Copy)]
struct Charsets {
    g0_line: bool,
    g1_line: bool,
    shift_out: bool,
}

impl Charsets {
    const ASCII: Self = Self { g0_line: false, g1_line: false, shift_out: false };
}

/// Tab stops after a reset: every 8 columns.
const DEFAULT_TABS: [bool; COLS] = {
    let mut tabs = [false; COLS];
    let mut x = 0;
    while x < COLS {
        tabs[x] = true;
        x += 8;
    }
    tabs
};

#[derive(Clone, Copy, PartialEq)]
enum State {
    Ground,
    Esc,
    Csi,
    /// OSC, DCS, APC, PM, SOS: a string ended by BEL or ST, discarded.
    Osc,
    OscEsc,
    Charset(u8), // b'(' or b')'
    /// ESC + intermediate byte(s) (`ESC # 8`, `ESC % G`, `ESC * 0`...):
    /// skipped up to the final byte.
    EscInter,
}

const MAX_PARAMS: usize = 16;

pub struct Vt {
    cells: [[Cell; COLS]; ROWS],
    /// Bit `c` set = column `c` of the row needs redrawing.
    dirty: [u128; ROWS],
    /// Full-screen scroll-ups not yet applied by the renderer.
    scrolled: usize,
    pub cursor_x: usize,
    pub cursor_y: usize,
    pub cursor_visible: bool,
    /// DECCKM (application cursor keys), for the keyboard encoder.
    pub app_cursor: bool,
    wrap_pending: bool,
    autowrap: bool,
    /// IRM: characters push the rest of the line to the right.
    insert: bool,
    origin_mode: bool,
    pen: Pen,
    saved: Saved,
    /// Alternate screen selected (there is no second buffer: switching
    /// only clears).
    alt: bool,
    /// Cursor to go back to when `CSI ? 1049 l` leaves it.
    main_cursor: Saved,
    top: usize,
    bottom: usize, // inclusive
    charsets: Charsets,
    tabs: [bool; COLS],
    state: State,
    params: [u16; MAX_PARAMS],
    nparams: usize,
    private: u8,
    /// CSI with intermediate bytes (`CSI ... $ r`): not supported, ignored.
    intermediate: bool,
    /// Bit i: parameter i followed a ':' (a sub-parameter, e.g. `38:2::r:g:b`).
    sub: u16,
    /// Last character put on the screen and its `Cell::width`, for REP.
    last: Option<(u16, u8)>,
    utf8_need: u8,
    utf8_cp: u32,
    /// Smallest code point the current UTF-8 sequence may encode
    /// (longer encodings are overlong and rejected).
    utf8_min: u32,
    /// Bytes the terminal must send back to the host (DSR/DA replies).
    pub replies: Vec<u8, 64>,
}

const ALL_DIRTY: u128 = (1u128 << COLS) - 1;

impl Default for Vt {
    fn default() -> Self {
        Self::new()
    }
}

impl Vt {
    pub fn new() -> Self {
        let mut vt = Self {
            cells: [[Cell::blank(DEFAULT_BG); COLS]; ROWS],
            dirty: [ALL_DIRTY; ROWS],
            scrolled: 0,
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: true,
            app_cursor: false,
            wrap_pending: false,
            autowrap: true,
            insert: false,
            origin_mode: false,
            pen: Pen::DEFAULT,
            saved: Saved::HOME,
            alt: false,
            main_cursor: Saved::HOME,
            top: 0,
            bottom: ROWS - 1,
            charsets: Charsets::ASCII,
            tabs: DEFAULT_TABS,
            state: State::Ground,
            params: [0; MAX_PARAMS],
            nparams: 0,
            private: 0,
            intermediate: false,
            sub: 0,
            last: None,
            utf8_need: 0,
            utf8_cp: 0,
            utf8_min: 0,
            replies: Vec::new(),
        };
        vt.reset();
        vt
    }

    pub fn reset(&mut self) {
        self.pen = Pen::DEFAULT;
        self.cells = [[Cell::blank(DEFAULT_BG); COLS]; ROWS];
        self.dirty = [ALL_DIRTY; ROWS];
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.cursor_visible = true;
        self.wrap_pending = false;
        self.autowrap = true;
        self.insert = false;
        self.last = None;
        self.origin_mode = false;
        self.top = 0;
        self.bottom = ROWS - 1;
        self.charsets = Charsets::ASCII;
        self.tabs = DEFAULT_TABS;
        self.state = State::Ground;
        self.saved = Saved::HOME;
        self.alt = false;
        self.main_cursor = self.saved;
        self.app_cursor = false;
    }

    // ------------------------------------------------------------ renderer API

    pub fn cell(&self, row: usize, col: usize) -> Cell {
        self.cells[row][col]
    }

    /// Take the number of full-screen scroll-ups since the last call.
    pub fn take_scrolled(&mut self) -> usize {
        core::mem::take(&mut self.scrolled)
    }

    /// Take (and clear) the dirty bitmap of a row.
    pub fn take_dirty(&mut self, row: usize) -> u128 {
        core::mem::take(&mut self.dirty[row])
    }

    pub fn mark_all_dirty(&mut self) {
        self.dirty = [ALL_DIRTY; ROWS];
    }

    // ------------------------------------------------------------------ input

    pub fn feed(&mut self, data: &[u8]) {
        for &b in data {
            self.byte(b);
        }
    }

    fn byte(&mut self, b: u8) {
        // C0 controls act in (almost) every state.
        match b {
            0x18 | 0x1a => {
                self.state = State::Ground;
                return;
            }
            0x1b if !matches!(self.state, State::Osc) => {
                self.state = State::Esc;
                self.utf8_need = 0;
                return;
            }
            _ => {}
        }
        match self.state {
            State::Ground => self.ground(b),
            State::Esc => self.esc(b),
            State::Csi => self.csi(b),
            State::Osc => match b {
                0x07 => self.state = State::Ground,
                0x1b => self.state = State::OscEsc,
                _ => {}
            },
            State::OscEsc => {
                if b == b'\\' {
                    self.state = State::Ground;
                } else {
                    // Not ST: the string was cut off (or was line noise) and
                    // a new sequence begins. Going on with the string would
                    // swallow everything, even a reset.
                    self.esc(b);
                }
            }
            State::EscInter => {
                if (0x30..=0x7e).contains(&b) {
                    self.state = State::Ground;
                } else if b < 0x20 {
                    self.control(b);
                }
            }
            State::Charset(which) => {
                let line = b == b'0';
                if which == b'(' {
                    self.charsets.g0_line = line;
                } else {
                    self.charsets.g1_line = line;
                }
                self.state = State::Ground;
            }
        }
    }

    fn ground(&mut self, b: u8) {
        if b < 0x20 || b == 0x7f {
            self.control(b);
            return;
        }
        // UTF-8 decoding
        if self.utf8_need > 0 {
            if b & 0xC0 == 0x80 {
                self.utf8_cp = (self.utf8_cp << 6) | u32::from(b & 0x3F);
                self.utf8_need -= 1;
                if self.utf8_need == 0 {
                    let cp = self.utf8_cp;
                    // Overlong forms, C1 controls, surrogates and values
                    // past U+10FFFF are not characters.
                    if cp < self.utf8_min.max(0xA0) || (0xD800..=0xDFFF).contains(&cp) || cp > 0x10FFFF {
                        self.put(b'?');
                    } else {
                        self.put_unicode(cp);
                    }
                }
                return;
            }
            self.utf8_need = 0;
            self.put(b'?');
        }
        match b {
            0x20..=0x7e => {
                let sets = self.charsets;
                let line = if sets.shift_out { sets.g1_line } else { sets.g0_line };
                if line {
                    self.put_narrow(dec_line(b));
                } else {
                    self.put(b);
                }
            }
            0xC0..=0xDF => {
                self.utf8_cp = u32::from(b & 0x1F);
                self.utf8_need = 1;
                self.utf8_min = 0x80;
            }
            0xE0..=0xEF => {
                self.utf8_cp = u32::from(b & 0x0F);
                self.utf8_need = 2;
                self.utf8_min = 0x800;
            }
            0xF0..=0xF7 => {
                self.utf8_cp = u32::from(b & 0x07);
                self.utf8_need = 3;
                self.utf8_min = 0x10000;
            }
            _ => self.put(b'?'),
        }
    }

    fn put_unicode(&mut self, cp: u32) {
        if cp == 0x3099 || cp == 0x309A {
            // Combining (han)dakuten, e.g. macOS file names in NFD: merge
            // into the kana just written. (Checked before is_wide: they
            // sit inside the wide kana block.)
            self.compose_kana(cp as u16);
        } else if is_wide(cp) {
            self.put_wide(u16::try_from(cp).unwrap_or(0xFFFD));
        } else if is_zero_width(cp) {
            // combining marks, ZWJ, variation selectors: not rendered
        } else {
            self.put_narrow(u16::try_from(cp).unwrap_or(u16::from(b'?')));
        }
    }

    fn control(&mut self, b: u8) {
        match b {
            0x07 => {} // BEL
            0x08 => {
                self.wrap_pending = false;
                self.cursor_x = self.cursor_x.saturating_sub(1);
            }
            0x09 => {
                self.wrap_pending = false;
                self.cursor_x = (self.cursor_x + 1..COLS).find(|&x| self.tabs[x]).unwrap_or(COLS - 1);
            }
            0x0a..=0x0c => self.linefeed(),
            0x0d => {
                self.wrap_pending = false;
                self.cursor_x = 0;
            }
            0x0e => self.charsets.shift_out = true,
            0x0f => self.charsets.shift_out = false,
            _ => {}
        }
    }

    fn put(&mut self, ch: u8) {
        self.put_narrow(u16::from(ch));
    }

    fn put_narrow(&mut self, ch: u16) {
        self.last = Some((ch, NARROW));
        if self.wrap_pending {
            self.wrap_pending = false;
            if self.autowrap {
                self.cursor_x = 0;
                self.linefeed();
            }
        }
        if self.insert {
            self.shift_chars(1, true);
        }
        let (x, y) = (self.cursor_x, self.cursor_y);
        let cell = self.pen.cell(ch, NARROW);
        self.set_cell(y, x, cell);
        self.fix_wide(y, x.saturating_sub(1), x + 2);
        if x + 1 >= COLS {
            self.wrap_pending = true;
        } else {
            self.cursor_x += 1;
        }
    }

    fn compose_kana(&mut self, mark: u16) {
        let y = self.cursor_y;
        let x = if self.wrap_pending { COLS.checked_sub(2) } else { self.cursor_x.checked_sub(2) };
        let Some(x) = x else { return };
        let cell = self.cells[y][x];
        if cell.width != WIDE_L {
            return;
        }
        if let Some(ch) = compose_kana(cell.ch, mark) {
            self.set_cell(y, x, Cell { ch, ..cell });
            self.last = Some((ch, WIDE_L));
        }
    }

    /// Put a two-cell character.
    fn put_wide(&mut self, cp: u16) {
        self.last = Some((cp, WIDE_L));
        if self.wrap_pending {
            self.wrap_pending = false;
            if self.autowrap {
                self.cursor_x = 0;
                self.linefeed();
            }
        }
        if self.cursor_x + 1 >= COLS {
            // Only one column left: wrap early (xterm) or overwrite the last two.
            if self.autowrap {
                let blank = self.blank();
                self.set_cell(self.cursor_y, self.cursor_x, blank);
                self.fix_wide(self.cursor_y, self.cursor_x.saturating_sub(1), COLS);
                self.cursor_x = 0;
                self.linefeed();
            } else {
                self.cursor_x = COLS - 2;
            }
        }
        if self.insert {
            self.shift_chars(2, true);
        }
        let (x, y) = (self.cursor_x, self.cursor_y);
        let left = self.pen.cell(cp, WIDE_L);
        let right = Cell { ch: u16::from(b' '), width: WIDE_R, ..left };
        self.set_cell(y, x, left);
        self.set_cell(y, x + 1, right);
        self.fix_wide(y, x.saturating_sub(1), x + 3);
        if x + 2 >= COLS {
            self.cursor_x = COLS - 1;
            self.wrap_pending = true;
        } else {
            self.cursor_x = x + 2;
        }
    }

    /// Replace halves of wide characters that lost their partner (after an
    /// overwrite, erase, insert or delete) in columns [from, to) by spaces.
    fn fix_wide(&mut self, row: usize, from: usize, to: usize) {
        for c in from..to.min(COLS) {
            let cell = self.cells[row][c];
            let orphan = match cell.width {
                WIDE_L => c + 1 >= COLS || self.cells[row][c + 1].width != WIDE_R,
                WIDE_R => c == 0 || self.cells[row][c - 1].width != WIDE_L,
                _ => false,
            };
            if orphan {
                self.set_cell(row, c, Cell { ch: u16::from(b' '), width: NARROW, ..cell });
            }
        }
    }

    fn set_cell(&mut self, row: usize, col: usize, cell: Cell) {
        if self.cells[row][col] != cell {
            self.cells[row][col] = cell;
            self.dirty[row] |= 1 << col;
        }
    }

    fn blank(&self) -> Cell {
        // Erased cells take the current background colour (xterm BCE).
        Cell::blank(if self.pen.reverse { self.pen.fg } else { self.pen.bg })
    }

    fn linefeed(&mut self) {
        self.wrap_pending = false;
        if self.cursor_y == self.bottom {
            self.scroll_up(1);
        } else if self.cursor_y + 1 < ROWS {
            self.cursor_y += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.wrap_pending = false;
        if self.cursor_y == self.top {
            self.scroll_down(1);
        } else {
            self.cursor_y = self.cursor_y.saturating_sub(1);
        }
    }

    /// Scroll the region [top, bottom] up by `n` lines.
    fn scroll_up(&mut self, n: usize) {
        let n = n.min(self.bottom - self.top + 1);
        let blank = self.blank();
        if self.top == 0 && self.bottom == ROWS - 1 {
            // Whole screen: rotate rows (and their dirty bits) so the renderer
            // can use hardware scroll; only the new rows need drawing.
            self.cells.rotate_left(n);
            self.dirty.rotate_left(n);
            for r in ROWS - n..ROWS {
                self.cells[r] = [blank; COLS];
                self.dirty[r] = ALL_DIRTY;
            }
            self.scrolled += n;
        } else {
            for r in self.top..=self.bottom {
                let src = r + n;
                self.cells[r] = if src <= self.bottom { self.cells[src] } else { [blank; COLS] };
                self.dirty[r] = ALL_DIRTY;
            }
        }
    }

    fn scroll_down(&mut self, n: usize) {
        let n = n.min(self.bottom - self.top + 1);
        let blank = self.blank();
        for r in (self.top..=self.bottom).rev() {
            self.cells[r] = if r >= self.top + n { self.cells[r - n] } else { [blank; COLS] };
            self.dirty[r] = ALL_DIRTY;
        }
    }

    fn erase(&mut self, row: usize, from: usize, to: usize) {
        let blank = self.blank();
        for c in from..to.min(COLS) {
            self.set_cell(row, c, blank);
        }
        self.fix_wide(row, from.saturating_sub(1), to + 1);
    }

    // -------------------------------------------------------------- escapes

    fn esc(&mut self, b: u8) {
        self.state = State::Ground;
        match b {
            b'[' => {
                self.state = State::Csi;
                self.params = [0; MAX_PARAMS];
                self.nparams = 0;
                self.private = 0;
                self.intermediate = false;
                self.sub = 0;
            }
            // OSC, DCS, SOS, PM, APC: strings up to ST / BEL, not used.
            b']' | b'P' | b'X' | b'^' | b'_' => self.state = State::Osc,
            b'(' | b')' => self.state = State::Charset(b),
            b'7' => self.save_cursor(),
            b'8' => self.restore_cursor(),
            b'D' => self.linefeed(),
            b'E' => {
                self.cursor_x = 0;
                self.linefeed();
            }
            b'H' => self.tabs[self.cursor_x] = true,
            b'M' => self.reverse_index(),
            b'c' => self.reset(),
            // Other sequences with intermediates (`ESC # 8`, `ESC % G`,
            // G2/G3 designation `ESC * 0`...): skip their final byte.
            0x20..=0x2f => self.state = State::EscInter,
            _ => {} // ESC = / ESC > (keypad modes) and others: ignored
        }
    }

    fn param(&self, i: usize, default: u16) -> usize {
        let v = if i < self.nparams { self.params[i] } else { 0 };
        usize::from(if v == 0 { default } else { v })
    }

    fn csi(&mut self, b: u8) {
        match b {
            b'0'..=b'9' => {
                if self.nparams == 0 {
                    self.nparams = 1;
                }
                let p = &mut self.params[self.nparams - 1];
                *p = p.saturating_mul(10).saturating_add(u16::from(b - b'0'));
            }
            b';' | b':' => {
                if self.nparams == 0 {
                    self.nparams = 1;
                }
                if self.nparams < MAX_PARAMS {
                    self.nparams += 1;
                    if b == b':' {
                        self.sub |= 1 << (self.nparams - 1);
                    }
                }
            }
            b'?' | b'>' | b'=' | b'<' => self.private = b,
            0x20..=0x2f => self.intermediate = true,
            0x40..=0x7e => {
                self.state = State::Ground;
                // Sequences with intermediates (DECCARA `$ r`, SL ` @`...)
                // are not supported: ignore rather than misread them.
                if !self.intermediate {
                    self.dispatch_csi(b);
                }
            }
            // C0 controls inside a sequence are executed; the sequence
            // goes on (CAN, SUB and ESC are handled in `byte`).
            0x00..=0x1f => self.control(b),
            _ => self.state = State::Ground,
        }
    }

    fn dispatch_csi(&mut self, f: u8) {
        match self.private {
            b'?' => return self.dec_private_mode(f),
            b'>' => {
                if f == b'c' {
                    let _ = self.replies.extend_from_slice(b"\x1b[>0;0;0c");
                }
                return;
            }
            0 => {}
            _ => return, // CSI = ..., CSI < ...: not supported
        }

        let n = self.param(0, 1);
        match f {
            b'A' => self.move_rel(0, -(n as isize)),
            b'B' | b'e' => self.move_rel(0, n as isize),
            b'C' | b'a' => self.move_rel(n as isize, 0),
            b'D' => self.move_rel(-(n as isize), 0),
            b'E' => {
                self.move_rel(0, n as isize);
                self.cursor_x = 0;
            }
            b'F' => {
                self.move_rel(0, -(n as isize));
                self.cursor_x = 0;
            }
            b'G' | b'`' => self.goto(n - 1, self.rel_row()),
            b'd' => self.goto(self.cursor_x, n - 1),
            b'H' | b'f' => {
                let (row, col) = (self.param(0, 1), self.param(1, 1));
                self.goto(col - 1, row - 1);
            }
            b'J' => self.erase_display(self.param(0, 0)),
            b'K' => self.erase_line(self.param(0, 0)),
            b'L' => self.lines_at_cursor(n, true),
            b'M' => self.lines_at_cursor(n, false),
            b'S' => self.scroll_up(n),
            b'T' => self.scroll_down(n),
            b'P' => self.shift_chars(n, false),
            b'@' => self.shift_chars(n, true),
            b'b' => self.repeat_last(n),
            b'I' => {
                for _ in 0..n.min(COLS) {
                    self.control(b'\t');
                }
            }
            b'Z' => {
                self.wrap_pending = false;
                for _ in 0..n.min(COLS) {
                    self.cursor_x = (0..self.cursor_x).rev().find(|&x| self.tabs[x]).unwrap_or(0);
                }
            }
            b'g' => match self.param(0, 0) {
                0 => self.tabs[self.cursor_x] = false,
                3 => self.tabs = [false; COLS],
                _ => {}
            },
            b'h' | b'l' => {
                // ANSI modes: only IRM (4).
                if self.params[..self.nparams].contains(&4) {
                    self.insert = f == b'h';
                }
            }
            b'X' => {
                let (x, y) = (self.cursor_x, self.cursor_y);
                self.erase(y, x, x + n);
            }
            b'm' => self.sgr(),
            b'r' => {
                let top = self.param(0, 1) - 1;
                // A bottom margin past the last row means the last row.
                let bottom = self.param(1, ROWS as u16).min(ROWS) - 1;
                if top < bottom {
                    self.top = top;
                    self.bottom = bottom;
                    self.goto(0, 0);
                }
            }
            b's' => self.save_cursor(),
            b'u' => self.restore_cursor(),
            b'n' => self.device_status(self.param(0, 0)),
            b'c' => {
                let _ = self.replies.extend_from_slice(b"\x1b[?1;2c");
            }
            _ => {}
        }
    }

    /// REP: the last character `n` times more, at most one line: programs
    /// use it for runs within a line, and with a longer one a remote could
    /// keep the terminal busy for seconds with a few bytes.
    fn repeat_last(&mut self, n: usize) {
        let Some((ch, width)) = self.last else { return };
        for _ in 0..n.min(COLS) {
            if width == WIDE_L { self.put_wide(ch) } else { self.put_narrow(ch) }
        }
    }

    /// `CSI ? Pm h` / `CSI ? Pm l` (DECSET / DECRST), and
    /// `CSI ? 5 W` (DECST8C): tab stops every 8 columns again.
    fn dec_private_mode(&mut self, f: u8) {
        let set = match f {
            b'W' if self.param(0, 0) == 5 => {
                self.tabs = DEFAULT_TABS;
                return;
            }
            b'h' => true,
            b'l' => false,
            _ => return,
        };
        for i in 0..self.nparams.max(1) {
            match self.params[i] {
                1 => self.app_cursor = set,
                6 => {
                    self.origin_mode = set;
                    self.goto(0, 0);
                }
                7 => self.autowrap = set,
                25 => self.cursor_visible = set,
                mode @ (47 | 1047 | 1049) => {
                    // Alternate screen: no second buffer, just clear.
                    // Leaving it when it is not in use does nothing.
                    if !set && !self.alt {
                        continue;
                    }
                    if set && !self.alt {
                        self.main_cursor = self.cursor();
                    }
                    self.alt = set;
                    let saved_pen = self.pen;
                    self.pen = Pen::DEFAULT;
                    self.erase_rows(0..ROWS);
                    self.pen = saved_pen;
                    if !set && mode == 1049 {
                        self.set_cursor(self.main_cursor);
                    }
                }
                _ => {}
            }
        }
    }

    fn erase_rows(&mut self, rows: core::ops::Range<usize>) {
        for r in rows {
            self.erase(r, 0, COLS);
        }
    }

    /// ED: 0 = cursor to end, 1 = start to cursor, 2 = whole screen.
    /// (3 = the lines scrolled off the screen, which are not kept.)
    fn erase_display(&mut self, mode: usize) {
        if mode > 2 {
            return;
        }
        self.wrap_pending = false;
        let (x, y) = (self.cursor_x, self.cursor_y);
        match mode {
            0 => {
                self.erase(y, x, COLS);
                self.erase_rows(y + 1..ROWS);
            }
            1 => {
                self.erase_rows(0..y);
                self.erase(y, 0, x + 1);
            }
            _ => self.erase_rows(0..ROWS),
        }
    }

    /// EL: 0 = cursor to end, 1 = start to cursor, 2 = whole line.
    fn erase_line(&mut self, mode: usize) {
        self.wrap_pending = false;
        let (x, y) = (self.cursor_x, self.cursor_y);
        match mode {
            0 => self.erase(y, x, COLS),
            1 => self.erase(y, 0, x + 1),
            _ => self.erase(y, 0, COLS),
        }
    }

    /// IL (`insert`) / DL: scroll the region below the cursor line.
    fn lines_at_cursor(&mut self, n: usize, insert: bool) {
        if self.cursor_y < self.top || self.cursor_y > self.bottom {
            return;
        }
        self.wrap_pending = false;
        let saved_top = self.top;
        self.top = self.cursor_y;
        if insert {
            self.scroll_down(n);
        } else {
            self.scroll_up(n);
        }
        self.top = saved_top;
        self.cursor_x = 0;
    }

    /// ICH (`insert`) / DCH: shift the rest of the line right / left by `n`.
    fn shift_chars(&mut self, n: usize, insert: bool) {
        self.wrap_pending = false;
        let (x, y) = (self.cursor_x, self.cursor_y);
        let n = n.min(COLS - x);
        let blank = self.blank();
        if insert {
            for c in (x..COLS).rev() {
                let cell = if c >= x + n { self.cells[y][c - n] } else { blank };
                self.set_cell(y, c, cell);
            }
        } else {
            for c in x..COLS {
                let cell = if c + n < COLS { self.cells[y][c + n] } else { blank };
                self.set_cell(y, c, cell);
            }
        }
        self.fix_wide(y, x.saturating_sub(1), COLS);
    }

    /// DSR: 5 = status, 6 = cursor position report.
    fn device_status(&mut self, what: usize) {
        match what {
            5 => {
                let _ = self.replies.extend_from_slice(b"\x1b[0n");
            }
            6 => {
                let mut buf = [0u8; 16];
                let len = fmt_cpr(&mut buf, self.rel_row() + 1, self.cursor_x + 1);
                let _ = self.replies.extend_from_slice(&buf[..len]);
            }
            _ => {}
        }
    }

    /// Number of sub-parameters (`:`-separated) right after parameter `i`.
    fn subparams(&self, i: usize) -> usize {
        (i + 1..self.nparams).take_while(|&k| self.sub & (1 << k) != 0).count()
    }

    fn sgr(&mut self) {
        let count = self.nparams.max(1);
        let mut i = 0;
        while i < count {
            let p = self.params[i];
            let nsub = self.subparams(i);
            if nsub > 0 {
                // Colon form: `38:5:n`, `38:2:r:g:b` or `38:2:cs:r:g:b` (with
                // a colour-space id, usually empty). Other attributes with
                // sub-parameters (`4:3` curly underline) are not rendered.
                if p == 38 || p == 48 {
                    let g = |k: usize| self.params[i + k];
                    let color = match g(1) {
                        5 if nsub >= 2 => xterm256_to_16(g(2)),
                        2 if nsub >= 5 => Some(rgb_to_16(g(3), g(4), g(5))),
                        2 if nsub >= 4 => Some(rgb_to_16(g(2), g(3), g(4))),
                        _ => None,
                    };
                    match (color, p) {
                        (Some(c), 38) => self.pen.fg = c,
                        (Some(c), _) => self.pen.bg = c,
                        (None, _) => {}
                    }
                }
                i += 1 + nsub;
                continue;
            }
            match p {
                0 => self.pen = Pen::DEFAULT,
                1 => self.pen.bold = true,
                22 => self.pen.bold = false,
                7 => self.pen.reverse = true,
                27 => self.pen.reverse = false,
                30..=37 => self.pen.fg = (p - 30) as u8,
                39 => self.pen.fg = DEFAULT_FG,
                40..=47 => self.pen.bg = (p - 40) as u8,
                49 => self.pen.bg = DEFAULT_BG,
                90..=97 => self.pen.fg = (p - 90 + 8) as u8,
                100..=107 => self.pen.bg = (p - 100 + 8) as u8,
                38 | 48 => {
                    // 38;5;n or 38;2;r;g;b
                    let color = match self.params.get(i + 1).copied() {
                        Some(5) => {
                            let c = xterm256_to_16(self.params.get(i + 2).copied().unwrap_or(0));
                            i += 2;
                            match c {
                                Some(c) => c,
                                None => {
                                    // Out-of-range index: ignored, like xterm.
                                    i += 1;
                                    continue;
                                }
                            }
                        }
                        Some(2) => {
                            let g = |k: usize| self.params.get(i + k).copied().unwrap_or(0);
                            let c = rgb_to_16(g(2), g(3), g(4));
                            i += 4;
                            c
                        }
                        _ => {
                            i += 1;
                            continue;
                        }
                    };
                    if p == 38 {
                        self.pen.fg = color;
                    } else {
                        self.pen.bg = color;
                    }
                }
                _ => {} // underline, blink, italic...: not rendered
            }
            i += 1;
        }
    }

    // ---------------------------------------------------------- cursor moves

    fn rel_row(&self) -> usize {
        if self.origin_mode { self.cursor_y.saturating_sub(self.top) } else { self.cursor_y }
    }

    fn goto(&mut self, col: usize, row: usize) {
        self.wrap_pending = false;
        let (min_y, max_y) = if self.origin_mode { (self.top, self.bottom) } else { (0, ROWS - 1) };
        self.cursor_x = col.min(COLS - 1);
        self.cursor_y = (row + min_y).min(max_y);
    }

    fn move_rel(&mut self, dx: isize, dy: isize) {
        self.wrap_pending = false;
        let x = (self.cursor_x as isize + dx).clamp(0, COLS as isize - 1);
        // Like xterm: moving up stops at the top margin if the cursor is
        // at or below it, moving down at the bottom margin if at or above.
        let min_y = if self.cursor_y >= self.top { self.top } else { 0 };
        let max_y = if self.cursor_y <= self.bottom { self.bottom } else { ROWS - 1 };
        let y = (self.cursor_y as isize + dy).clamp(min_y as isize, max_y as isize);
        self.cursor_x = x as usize;
        self.cursor_y = y as usize;
    }

    fn cursor(&self) -> Saved {
        Saved { x: self.cursor_x, y: self.cursor_y, pen: self.pen, charsets: self.charsets }
    }

    fn set_cursor(&mut self, s: Saved) {
        self.cursor_x = s.x.min(COLS - 1);
        self.cursor_y = s.y.min(ROWS - 1);
        self.pen = s.pen;
        self.charsets = s.charsets;
        self.wrap_pending = false;
    }

    fn save_cursor(&mut self) {
        self.saved = self.cursor();
    }

    fn restore_cursor(&mut self) {
        self.set_cursor(self.saved);
    }
}

fn fmt_cpr(buf: &mut [u8; 16], row: usize, col: usize) -> usize {
    let mut n = 0;
    let mut push = |b: u8| {
        buf[n] = b;
        n += 1;
    };
    push(0x1b);
    push(b'[');
    for (k, v) in [row, col].into_iter().enumerate() {
        if v >= 100 {
            push(b'0' + (v / 100) as u8);
        }
        if v >= 10 {
            push(b'0' + ((v / 10) % 10) as u8);
        }
        push(b'0' + (v % 10) as u8);
        push(if k == 0 { b';' } else { b'R' });
    }
    n
}

/// DEC special graphics (ESC ( 0) as Unicode (xterm's table).
fn dec_line(b: u8) -> u16 {
    match b {
        b'`' => 0x25C6, // diamond
        b'a' => 0x2592, // checker board
        b'f' => 0x00B0, // degree
        b'g' => 0x00B1, // plus/minus
        b'j' => 0x2518,
        b'k' => 0x2510,
        b'l' => 0x250C,
        b'm' => 0x2514,
        b'n' => 0x253C,
        b'o' => 0x23BA, // scan lines 1, 3, 7, 9
        b'p' => 0x23BB,
        b'q' => 0x2500,
        b'r' => 0x23BC,
        b's' => 0x23BD,
        b't' => 0x251C,
        b'u' => 0x2524,
        b'v' => 0x2534,
        b'w' => 0x252C,
        b'x' => 0x2502,
        b'y' => 0x2264,
        b'z' => 0x2265,
        b'{' => 0x03C0,
        b'|' => 0x2260,
        b'}' => 0x00A3,
        b'~' => 0x00B7,
        _ => u16::from(b),
    }
}

/// Kana + combining dakuten (U+3099) / handakuten (U+309A) -> precomposed.
fn compose_kana(base: u16, mark: u16) -> Option<u16> {
    let voiced = mark == 0x3099;
    match (base, voiced) {
        (0x3046, true) => return Some(0x3094), // う -> ゔ
        (0x30A6, true) => return Some(0x30F4), // ウ -> ヴ
        (0x30EF..=0x30F2, true) => return Some(base + 8), // ワヰヱヲ -> ヷヸヹヺ
        _ => {}
    }
    // Katakana 30A1..30F6 mirror hiragana 3041..3096.
    let (hira, shift) = if (0x30A1..=0x30F6).contains(&base) { (base - 0x60, 0x60) } else { (base, 0) };
    let ka_to_chi = (0x304B..=0x3061).contains(&hira) && (hira - 0x304B) % 2 == 0;
    let tsu_te_to = matches!(hira, 0x3064 | 0x3066 | 0x3068);
    let ha_row = matches!(hira, 0x306F | 0x3072 | 0x3075 | 0x3078 | 0x307B);
    let composed = match voiced {
        true if ka_to_chi || tsu_te_to || ha_row => hira + 1,
        false if ha_row => hira + 2,
        _ => return None,
    };
    Some(composed + shift)
}

/// Characters that take no cell (combining marks, joiners, selectors).
fn is_zero_width(cp: u32) -> bool {
    matches!(cp,
        0x0300..=0x036F | 0x200B..=0x200F | 0x2028..=0x202E | 0x2060..=0x2064 | 0x20D0..=0x20FF |
        0x3099 | 0x309A | 0xFE00..=0xFE0F | 0xFEFF | 0xE0100..=0xE01EF)
}

/// East Asian Wide / Fullwidth and emoji presentation characters, as
/// glibc's wcwidth (Unicode 9+) counts them, so the host and this
/// terminal agree on where the cursor is.
fn is_wide(cp: u32) -> bool {
    matches!(cp,
        0x1100..=0x115F | 0x231A..=0x231B | 0x2329..=0x232A | 0x23E9..=0x23EC | 0x23F0 | 0x23F3 |
        0x25FD..=0x25FE | 0x2614..=0x2615 | 0x2648..=0x2653 | 0x267F | 0x2693 | 0x26A1 |
        0x26AA..=0x26AB | 0x26BD..=0x26BE | 0x26C4..=0x26C5 | 0x26CE | 0x26D4 | 0x26EA |
        0x26F2..=0x26F3 | 0x26F5 | 0x26FA | 0x26FD | 0x2705 | 0x270A..=0x270B | 0x2728 | 0x274C |
        0x274E | 0x2753..=0x2755 | 0x2757 | 0x2795..=0x2797 | 0x27B0 | 0x27BF | 0x2B1B..=0x2B1C |
        0x2B50 | 0x2B55 |
        0x2E80..=0x303E | 0x3041..=0x33FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF |
        0xA000..=0xA4CF | 0xA960..=0xA97F | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE10..=0xFE19 |
        0xFE30..=0xFE6F | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6 |
        0x16FE0..=0x16FE4 | 0x17000..=0x18CFF | 0x1B000..=0x1B2FF |
        0x1F004 | 0x1F0CF | 0x1F18E | 0x1F191..=0x1F19A | 0x1F200..=0x1F2FF |
        0x1F300..=0x1F320 | 0x1F32D..=0x1F335 | 0x1F337..=0x1F37C | 0x1F37E..=0x1F393 |
        0x1F3A0..=0x1F3CA | 0x1F3CF..=0x1F3D3 | 0x1F3E0..=0x1F3F0 | 0x1F3F4 | 0x1F3F8..=0x1F43E |
        0x1F440 | 0x1F442..=0x1F4FC | 0x1F4FF..=0x1F53D | 0x1F54B..=0x1F54E | 0x1F550..=0x1F567 |
        0x1F57A | 0x1F595..=0x1F596 | 0x1F5A4 | 0x1F5FB..=0x1F64F | 0x1F680..=0x1F6C5 | 0x1F6CC |
        0x1F6D0..=0x1F6D2 | 0x1F6D5..=0x1F6D7 | 0x1F6DC..=0x1F6DF | 0x1F6EB..=0x1F6EC |
        0x1F6F4..=0x1F6FC | 0x1F7E0..=0x1F7EB | 0x1F7F0 | 0x1F90C..=0x1F93A | 0x1F93C..=0x1F945 |
        0x1F947..=0x1F9FF | 0x1FA70..=0x1FAFF | 0x20000..=0x2FFFD | 0x30000..=0x3FFFD)
}

/// Map an xterm 256-colour index to the 16-colour palette
/// (None for an index past 255).
fn xterm256_to_16(n: u16) -> Option<u8> {
    Some(match n {
        0..=15 => n as u8,
        16..=231 => {
            let n = n - 16;
            let (r, g, b) = (n / 36, (n / 6) % 6, n % 6);
            let lv = |v: u16| if v == 0 { 0 } else { 55 + v * 40 };
            rgb_to_16(lv(r), lv(g), lv(b))
        }
        232..=255 => {
            let level = 8 + (n - 232) * 10;
            rgb_to_16(level, level, level)
        }
        _ => return None,
    })
}

/// Nearest of the 16 ANSI colours (simple threshold quantisation).
fn rgb_to_16(r: u16, g: u16, b: u16) -> u8 {
    let max = r.max(g).max(b);
    if max < 64 {
        return 0;
    }
    let th = max / 2;
    let idx = u8::from(r > th) | (u8::from(g > th) << 1) | (u8::from(b > th) << 2);
    let bright = max > 191;
    match (idx, bright) {
        (0, _) => 8,
        (7, false) => 7,
        (7, true) => 15,
        (i, true) => i + 8,
        (i, false) => i,
    }
}

//! Line editing for the shell, independent of the terminal I/O.
//!
//! `LineEditor` handles the interactive command line (history, escape
//! sequences, CR LF); `prompt_feed` handles one-off prompts such as
//! passwords. Both return what the terminal driver must do next.

use heapless::{Deque, String};
use zeroize::Zeroize;

pub const LINE_MAX: usize = 128;
pub const HISTORY: usize = 8;

pub type Line = String<LINE_MAX>;

/// Bytes that erase the character left of the cursor.
pub const ERASE_CHAR: &[u8] = b"\x08 \x08";

/// What the driver has to do after a key.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Nothing,
    /// This printable character was typed at the cursor.
    Echo(u8),
    /// The character left of the cursor was erased.
    Erase,
    /// The character at the cursor was deleted.
    Delete,
    /// The cursor moves this many characters (negative: to the left).
    Move(isize),
    /// The line is full: ring the bell.
    Bell,
    /// Clear the line and redraw prompt + `line()`.
    Redraw,
    /// Enter: print a newline, run `take_command()`, show the prompt.
    Submit,
    /// Ctrl-C: print `^C`, newline and the prompt (the line is cleared).
    Cancel,
    /// Ctrl-D on an empty line: log out.
    Logout,
    /// Ctrl-L: clear the screen, then prompt + `line()`.
    ClearScreen,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EscState {
    Ground,
    Escape,
    Csi,
}

impl EscState {
    /// State after `b`, the byte that follows an ESC.
    fn after_escape(self, b: u8) -> Self {
        match b {
            b'[' | b'O' => EscState::Csi,
            0x1b => EscState::Escape, // Alt + arrow key: ESC ESC [ A
            _ => EscState::Ground,
        }
    }
}

/// Command line editor.
///
/// Keys: Backspace, Ctrl-C (cancel line), Ctrl-D (logout on empty line),
/// Ctrl-U (kill line), Ctrl-L (clear screen), Up/Down (history),
/// Left/Right, Home / Ctrl-A, End / Ctrl-E, Delete.
pub struct LineEditor {
    /// ASCII only, so byte and character positions are the same.
    line: Line,
    cursor: usize,
    history: Deque<Line, HISTORY>,
    /// Position while browsing history: None = editing a new line.
    hist_pos: Option<usize>,
    esc: EscState,
    /// Number in the current escape sequence (`ESC [ 3 ~`).
    esc_param: u16,
    last_cr: bool,
}

impl Default for LineEditor {
    fn default() -> Self {
        Self::new()
    }
}

impl LineEditor {
    pub const fn new() -> Self {
        Self {
            line: String::new(),
            cursor: 0,
            history: Deque::new(),
            hist_pos: None,
            esc: EscState::Ground,
            esc_param: 0,
            last_cr: false,
        }
    }

    /// The line being edited.
    pub fn line(&self) -> &str {
        &self.line
    }

    /// The part of the line from the cursor on.
    pub fn tail(&self) -> &str {
        &self.line[self.cursor..]
    }

    fn move_to(&mut self, cursor: usize) -> Action {
        let by = cursor as isize - self.cursor as isize;
        self.cursor = cursor;
        if by == 0 { Action::Nothing } else { Action::Move(by) }
    }

    fn insert(&mut self, b: u8) -> Action {
        if self.line.len() == LINE_MAX {
            return Action::Bell;
        }
        let tail = Line::try_from(self.tail()).unwrap_or_default();
        self.line.truncate(self.cursor);
        let _ = self.line.push(char::from(b));
        let _ = self.line.push_str(&tail);
        self.cursor += 1;
        Action::Echo(b)
    }

    pub fn feed(&mut self, b: u8) -> Action {
        // ANSI escape sequences (arrow keys etc.)
        match self.esc {
            EscState::Escape => {
                self.esc = self.esc.after_escape(b);
                self.esc_param = 0;
                return Action::Nothing;
            }
            EscState::Csi => {
                if (0x40..=0x7e).contains(&b) {
                    self.esc = EscState::Ground;
                    return self.escape_key(b);
                }
                if b.is_ascii_digit() {
                    self.esc_param = self.esc_param.saturating_mul(10).saturating_add(u16::from(b - b'0'));
                }
                return Action::Nothing;
            }
            EscState::Ground => {}
        }

        let was_cr = self.last_cr;
        self.last_cr = b == b'\r';

        match b {
            b'\n' if was_cr => Action::Nothing, // CR LF counts as one Enter
            b'\r' | b'\n' => Action::Submit,
            0x7f | 0x08 => {
                if self.cursor == 0 {
                    return Action::Nothing;
                }
                self.cursor -= 1;
                self.line.remove(self.cursor);
                Action::Erase
            }
            0x01 => self.move_to(0),
            0x05 => self.move_to(self.line.len()),
            0x03 => {
                self.line.clear();
                self.cursor = 0;
                self.hist_pos = None;
                Action::Cancel
            }
            0x04 if self.line.is_empty() => Action::Logout,
            0x15 => {
                self.line.clear();
                self.cursor = 0;
                Action::Redraw
            }
            0x0c => Action::ClearScreen,
            0x1b => {
                self.esc = EscState::Escape;
                Action::Nothing
            }
            0x20..=0x7e => self.insert(b),
            _ => Action::Nothing,
        }
    }

    /// Cursor and editing keys; `b` is the last byte of the sequence.
    fn escape_key(&mut self, b: u8) -> Action {
        let end = self.line.len();
        match (b, self.esc_param) {
            (b'A' | b'B', _) => self.history_key(b),
            (b'C', _) => self.move_to((self.cursor + 1).min(end)),
            (b'D', _) => self.move_to(self.cursor.saturating_sub(1)),
            // Home and End have several codes, depending on the terminal.
            (b'H', _) | (b'~', 1 | 7) => self.move_to(0),
            (b'F', _) | (b'~', 4 | 8) => self.move_to(end),
            (b'~', 3) if self.cursor < end => {
                self.line.remove(self.cursor);
                Action::Delete
            }
            _ => Action::Nothing,
        }
    }

    /// Up/Down: move through the history.
    fn history_key(&mut self, b: u8) -> Action {
        let len = self.history.len();
        let new_pos = match (b, self.hist_pos) {
            (b'A', None) if len > 0 => Some(len - 1),
            (b'A', Some(p)) if p > 0 => Some(p - 1),
            (b'B', Some(p)) if p + 1 < len => Some(p + 1),
            (b'B', Some(_)) => None,
            _ => return Action::Nothing,
        };
        self.hist_pos = new_pos;
        self.line = match new_pos {
            Some(p) => self.history.iter().nth(p).cloned().unwrap_or_default(),
            None => Line::new(),
        };
        self.cursor = self.line.len();
        Action::Redraw
    }

    /// After `Action::Submit`: the trimmed command (empty for a blank line),
    /// added to the history. The editor starts a new line.
    pub fn take_command(&mut self) -> Line {
        let line = core::mem::take(&mut self.line);
        self.cursor = 0;
        self.hist_pos = None;
        let cmd = Line::try_from(line.trim()).unwrap_or_default();
        if !cmd.is_empty() && self.history.back() != Some(&cmd) {
            if self.history.is_full() {
                self.history.pop_front();
            }
            let _ = self.history.push_back(cmd.clone());
        }
        cmd
    }
}

/// Result of a key in a one-off prompt.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PromptAction {
    Nothing,
    /// Echo this character (only if echo is on).
    Echo(u8),
    /// Erase one character (only if echo is on).
    Erase,
    /// Enter: the input is complete (check `Prompt::too_long`).
    Done,
    /// Ctrl-C / Ctrl-D: abandon the prompt.
    Cancel,
}

/// One-off prompt input (`login:`, `Password:`, `yes/no`).
///
/// Escape sequences (arrow and function keys) are ignored rather than
/// typed in. Input longer than `N` or with non-ASCII characters (which are
/// not supported) is remembered so the caller can refuse it instead of
/// silently using a password with characters missing.
pub struct Prompt<const N: usize> {
    line: String<N>,
    esc: EscState,
    too_long: bool,
    non_ascii: bool,
}

/// The input may be a password.
impl<const N: usize> Drop for Prompt<N> {
    fn drop(&mut self) {
        wipe(&mut self.line);
    }
}

/// Clear `s` and overwrite its whole buffer, erased characters included.
pub fn wipe<const N: usize>(s: &mut String<N>) {
    while s.push('\0').is_ok() {}
    s.as_mut_str().zeroize();
    s.clear();
}

impl<const N: usize> Default for Prompt<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Prompt<N> {
    pub const fn new() -> Self {
        Self { line: String::new(), esc: EscState::Ground, too_long: false, non_ascii: false }
    }

    /// More than `N` characters were typed.
    pub fn too_long(&self) -> bool {
        self.too_long
    }

    /// Non-ASCII characters were typed (and left out).
    pub fn non_ascii(&self) -> bool {
        self.non_ascii
    }

    /// The input so far (cleared by `take`).
    pub fn line_mut(&mut self) -> &mut String<N> {
        &mut self.line
    }

    pub fn take(&mut self) -> String<N> {
        let line = self.line.clone();
        wipe(&mut self.line);
        line
    }

    pub fn feed(&mut self, b: u8) -> PromptAction {
        match self.esc {
            EscState::Escape => {
                self.esc = self.esc.after_escape(b);
                return PromptAction::Nothing;
            }
            EscState::Csi => {
                if (0x40..=0x7e).contains(&b) {
                    self.esc = EscState::Ground;
                }
                return PromptAction::Nothing;
            }
            EscState::Ground => {}
        }
        match b {
            b'\r' | b'\n' => PromptAction::Done,
            0x03 | 0x04 => PromptAction::Cancel,
            0x1b => {
                self.esc = EscState::Escape;
                PromptAction::Nothing
            }
            0x7f | 0x08 => {
                if self.too_long || self.non_ascii {
                    // Some characters were dropped: erasing one
                    // of them must not take one off the stored text.
                    PromptAction::Nothing
                } else if self.line.pop().is_some() {
                    PromptAction::Erase
                } else {
                    PromptAction::Nothing
                }
            }
            c @ 0x20..=0x7e => {
                if self.line.push(c as char).is_ok() {
                    PromptAction::Echo(c)
                } else {
                    self.too_long = true;
                    PromptAction::Nothing
                }
            }
            0x80.. => {
                self.non_ascii = true;
                PromptAction::Nothing
            }
            _ => PromptAction::Nothing,
        }
    }
}

/// Cursor bookkeeping for the command line, so that editing works when
/// prompt + line are wider than the terminal.
///
/// The view breaks the line itself (CR LF) every `cols` cells instead of
/// relying on the terminal's own wrapping, so it stays correct on any
/// terminal at least `cols` wide. Every method appends the bytes to send
/// to `out`. Text must be printable ASCII (one cell per byte).
pub struct View {
    cols: usize,
    /// Cells from the start of the prompt to the cursor.
    pos: usize,
    /// Cells from the start of the prompt to the end of the line.
    end: usize,
    /// The cursor is still on the last cell of a row, after its character;
    /// the break to the next row is sent before the next character (like a
    /// terminal's pending wrap).
    at_edge: bool,
}

/// Bytes produced by one `View` call (a prompt + full line fits).
pub type ViewOut = String<512>;

impl View {
    pub const fn new(cols: usize) -> Self {
        Self { cols: if cols < 2 { 2 } else { cols }, pos: 0, end: 0, at_edge: false }
    }

    /// Terminal width this view assumes.
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// The cursor is at the start of a new prompt.
    pub fn start(&mut self) {
        self.pos = 0;
        self.end = 0;
        self.at_edge = false;
    }

    /// Write printable text at the cursor.
    pub fn put(&mut self, text: &str, out: &mut ViewOut) {
        for c in text.chars() {
            if self.at_edge {
                let _ = out.push_str("\r\n");
                self.at_edge = false;
            }
            let _ = out.push(c);
            self.pos += 1;
            if self.pos.is_multiple_of(self.cols) {
                self.at_edge = true;
            }
        }
        self.end = self.end.max(self.pos);
    }

    /// Show what `action` changed in the line of `ed` (typing, erasing and
    /// moving; the other actions are up to the caller).
    pub fn show(&mut self, action: Action, ed: &LineEditor, out: &mut ViewOut) {
        match action {
            Action::Echo(b) => {
                self.put(char::from(b).encode_utf8(&mut [0; 4]), out);
                self.put_tail(ed.tail(), out);
            }
            Action::Erase if ed.tail().is_empty() => self.erase(out),
            Action::Erase => {
                self.go(self.pos.saturating_sub(1), out);
                self.put_tail(ed.tail(), out);
            }
            Action::Delete => self.put_tail(ed.tail(), out),
            Action::Move(by) => self.go(self.pos.saturating_add_signed(by), out),
            _ => {}
        }
    }

    /// Move to the end of the line.
    pub fn go_to_end(&mut self, out: &mut ViewOut) {
        self.go(self.end, out);
    }

    /// Replace everything from the cursor on by `tail`; the cursor stays.
    fn put_tail(&mut self, tail: &str, out: &mut ViewOut) {
        let (at, old_end) = (self.pos, self.end);
        self.put(tail, out);
        let end = self.pos;
        while self.pos < old_end {
            self.put(" ", out);
        }
        self.end = end;
        self.go(at, out);
    }

    /// Row (from the start of the prompt) and column of the cursor.
    fn row_col(&self) -> (usize, usize) {
        if self.at_edge {
            (self.pos / self.cols - 1, self.cols - 1)
        } else {
            (self.pos / self.cols, self.pos % self.cols)
        }
    }

    /// Move the cursor to cell `pos` of the prompt + line.
    fn go(&mut self, pos: usize, out: &mut ViewOut) {
        use core::fmt::Write as _;
        let pos = pos.min(self.end);
        // The row after a full last row may not exist on the screen yet.
        let at_edge = pos == self.end && pos > 0 && pos.is_multiple_of(self.cols);
        if (pos, at_edge) == (self.pos, self.at_edge) {
            return;
        }
        let (from, _) = self.row_col();
        self.pos = pos;
        self.at_edge = at_edge;
        let (row, col) = self.row_col();
        if row < from {
            let _ = write!(out, "\x1b[{}A", from - row);
        } else if row > from {
            let _ = write!(out, "\x1b[{}B", row - from);
        }
        let _ = write!(out, "\x1b[{}G", col + 1);
    }

    /// Erase the character left of the cursor, at the end of the line.
    pub fn erase(&mut self, out: &mut ViewOut) {
        if self.pos == 0 {
            return;
        }
        use core::fmt::Write as _;
        if self.at_edge {
            // On the last cell of the row with a pending wrap. CHA first:
            // it clears the pending wrap, so the space lands on that cell
            // instead of wrapping to the next row; CHA again moves back.
            let _ = write!(out, "\x1b[{c}G \x1b[{c}G", c = self.cols);
            self.at_edge = false;
        } else if self.pos.is_multiple_of(self.cols) {
            // At the start of a row: the character is at the end of the
            // row above.
            let _ = write!(out, "\x1b[A\x1b[{c}G \x1b[{c}G", c = self.cols);
        } else {
            let _ = out.push_str("\x08 \x08");
        }
        self.pos -= 1;
        self.end = self.pos;
    }

    /// Move to the start of the prompt and clear everything after it, so
    /// the caller can `put` prompt + line again.
    pub fn rewind(&mut self, out: &mut ViewOut) {
        use core::fmt::Write as _;
        let (row, _) = self.row_col();
        let _ = out.push('\r');
        if row > 0 {
            let _ = write!(out, "\x1b[{}A", row);
        }
        let _ = out.push_str("\x1b[J");
        self.start();
    }
}

/// Find a cursor position report (`ESC [ row ; col R`) whose column
/// passes `accept`. Returns its byte range, the row and the column. Others are
/// skipped: Shift/Ctrl+F3 send the same shape (`ESC [ 1 ; 2 R`), with the
/// modifier code (2..16) in place of the column.
pub fn find_cpr(buf: &[u8], accept: impl Fn(usize) -> bool) -> Option<(core::ops::Range<usize>, usize, usize)> {
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] == 0x1b
            && buf[i + 1] == b'['
            && let Some((len, row, col)) = parse_cpr(&buf[i + 2..])
            && accept(col)
        {
            return Some((i..i + 2 + len, row, col));
        }
        i += 1;
    }
    None
}

/// `row ; col R` after the CSI: (length, row, col).
fn parse_cpr(b: &[u8]) -> Option<(usize, usize, usize)> {
    let digits = |s: &[u8]| s.iter().take_while(|c| c.is_ascii_digit()).count();
    let n1 = digits(b);
    if n1 == 0 || n1 > 5 || b.get(n1) != Some(&b';') {
        return None;
    }
    let rest = &b[n1 + 1..];
    let n2 = digits(rest);
    if n2 == 0 || n2 > 5 || rest.get(n2) != Some(&b'R') {
        return None;
    }
    let number = |s: &[u8]| core::str::from_utf8(s).ok()?.parse().ok();
    Some((n1 + 1 + n2 + 1, number(&b[..n1])?, number(&rest[..n2])?))
}

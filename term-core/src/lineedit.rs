//! Line editing for the shell, independent of the terminal I/O.
//!
//! `LineEditor` handles the interactive command line (history, escape
//! sequences, CR LF); `prompt_feed` handles one-off prompts such as
//! passwords. Both return what the terminal driver must do next.

use heapless::{Deque, String};

pub const LINE_MAX: usize = 128;
pub const HISTORY: usize = 8;

pub type Line = String<LINE_MAX>;

/// Bytes that erase the character left of the cursor.
pub const ERASE_CHAR: &[u8] = b"\x08 \x08";

/// What the driver has to do after a key.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Nothing,
    /// Echo this printable character.
    Echo(u8),
    /// Erase one character (`ERASE_CHAR`).
    Erase,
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

/// Command line editor.
///
/// Keys: Backspace, Ctrl-C (cancel line), Ctrl-D (logout on empty line),
/// Ctrl-U (kill line), Ctrl-L (clear screen), Up/Down (history).
pub struct LineEditor {
    line: Line,
    history: Deque<Line, HISTORY>,
    /// Position while browsing history: None = editing a new line.
    hist_pos: Option<usize>,
    esc: EscState,
    last_cr: bool,
}

impl Default for LineEditor {
    fn default() -> Self {
        Self::new()
    }
}

impl LineEditor {
    pub const fn new() -> Self {
        Self { line: String::new(), history: Deque::new(), hist_pos: None, esc: EscState::Ground, last_cr: false }
    }

    /// The line being edited.
    pub fn line(&self) -> &str {
        &self.line
    }

    pub fn feed(&mut self, b: u8) -> Action {
        // ANSI escape sequences (arrow keys etc.)
        match self.esc {
            EscState::Escape => {
                self.esc = if b == b'[' || b == b'O' { EscState::Csi } else { EscState::Ground };
                return Action::Nothing;
            }
            EscState::Csi => {
                if (0x40..=0x7e).contains(&b) {
                    self.esc = EscState::Ground;
                    return self.history_key(b);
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
                if self.line.pop().is_some() {
                    Action::Erase
                } else {
                    Action::Nothing
                }
            }
            0x03 => {
                self.line.clear();
                self.hist_pos = None;
                Action::Cancel
            }
            0x04 if self.line.is_empty() => Action::Logout,
            0x15 => {
                self.line.clear();
                Action::Redraw
            }
            0x0c => Action::ClearScreen,
            0x1b => {
                self.esc = EscState::Escape;
                Action::Nothing
            }
            0x20..=0x7e => {
                if self.line.push(b as char).is_ok() {
                    Action::Echo(b)
                } else {
                    Action::Bell
                }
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
        Action::Redraw
    }

    /// After `Action::Submit`: the trimmed command (empty for a blank line),
    /// added to the history. The editor starts a new line.
    pub fn take_command(&mut self) -> Line {
        let line = core::mem::take(&mut self.line);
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
    /// Enter: the line is complete.
    Done,
    /// Ctrl-C / Ctrl-D: abandon the prompt.
    Cancel,
}

/// One key of a prompt (`login:`, `Password:`, `yes/no`), editing `line`.
pub fn prompt_feed<const N: usize>(line: &mut String<N>, b: u8) -> PromptAction {
    match b {
        b'\r' | b'\n' => PromptAction::Done,
        0x03 | 0x04 => PromptAction::Cancel,
        0x7f | 0x08 => {
            if line.pop().is_some() {
                PromptAction::Erase
            } else {
                PromptAction::Nothing
            }
        }
        c @ 0x20..=0x7e => {
            if line.push(c as char).is_ok() {
                PromptAction::Echo(c)
            } else {
                PromptAction::Nothing
            }
        }
        _ => PromptAction::Nothing,
    }
}

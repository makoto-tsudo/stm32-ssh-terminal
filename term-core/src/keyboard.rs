//! HID boot-keyboard reports -> terminal input bytes (no_std, source independent).
//!
//! Any keyboard source that yields standard 8-byte boot reports
//! (`[modifiers, reserved, key0..key5]`) feeds `KeyboardState::report()`:
//! today the CH9350L UART bridge (ch9350.rs), later a USB host driver.

use heapless::Vec;

pub type Out = Vec<u8, 32>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Us,
    Jis,
}

const MOD_CTRL: u8 = 0x01 | 0x10;
const MOD_SHIFT: u8 = 0x02 | 0x20;
const MOD_ALT: u8 = 0x04 | 0x40;

const KEY_CAPS: u8 = 0x39;
const KEY_NUMLOCK: u8 = 0x53;
const ROLLOVER: u8 = 0x01;

pub struct KeyboardState {
    prev: [u8; 6],
    mods: u8,
    caps: bool,
    num: bool,
    /// Key to auto-repeat while held (usage code).
    repeat: Option<u8>,
}

impl Default for KeyboardState {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyboardState {
    pub const fn new() -> Self {
        Self { prev: [0; 6], mods: 0, caps: false, num: true, repeat: None }
    }

    /// Process a boot report. Bytes for newly pressed keys go to `out`.
    pub fn report(&mut self, r: &[u8; 8], layout: Layout, app_cursor: bool, out: &mut Out) {
        let keys = [r[2], r[3], r[4], r[5], r[6], r[7]];
        if keys.contains(&ROLLOVER) {
            return; // too many keys: report carries no key information
        }
        self.mods = r[0];
        for &k in keys.iter().filter(|&&k| k > ROLLOVER) {
            if self.prev.contains(&k) {
                continue;
            }
            match k {
                KEY_CAPS => self.caps = !self.caps,
                KEY_NUMLOCK => self.num = !self.num,
                _ => {
                    let before = out.len();
                    self.encode(k, layout, app_cursor, out);
                    if out.len() > before {
                        self.repeat = Some(k);
                    }
                }
            }
        }
        if let Some(k) = self.repeat
            && !keys.contains(&k)
        {
            self.repeat = None;
        }
        self.prev = keys;
    }

    /// The key that auto-repeats while held, if any.
    pub fn repeat_key(&self) -> Option<u8> {
        self.repeat
    }

    pub fn is_repeating(&self) -> bool {
        self.repeat.is_some()
    }

    /// A report was lost. It may have been a release, which is not sent
    /// again: take all keys as released, so that none repeats forever and
    /// pressing the same key again works.
    pub fn report_lost(&mut self) {
        self.prev = [0; 6];
        self.repeat = None;
    }

    /// Bytes for one auto-repeat of the held key.
    pub fn repeat(&self, layout: Layout, app_cursor: bool, out: &mut Out) {
        if let Some(k) = self.repeat {
            self.encode(k, layout, app_cursor, out);
        }
    }

    fn encode(&self, k: u8, layout: Layout, app: bool, out: &mut Out) {
        let shift = self.mods & MOD_SHIFT != 0;
        let ctrl = self.mods & MOD_CTRL != 0;
        let alt = self.mods & MOD_ALT != 0;

        let seq: &[u8] = match k {
            0x28 | 0x58 => b"\r",
            0x29 => b"\x1b",
            0x2A => b"\x7f",
            0x2B if shift => b"\x1b[Z",
            0x2B => b"\t",
            0x3A => b"\x1bOP",
            0x3B => b"\x1bOQ",
            0x3C => b"\x1bOR",
            0x3D => b"\x1bOS",
            0x3E => b"\x1b[15~",
            0x3F => b"\x1b[17~",
            0x40 => b"\x1b[18~",
            0x41 => b"\x1b[19~",
            0x42 => b"\x1b[20~",
            0x43 => b"\x1b[21~",
            0x44 => b"\x1b[23~",
            0x45 => b"\x1b[24~",
            0x49 => b"\x1b[2~",
            0x4A => cursor(app, b'H'),
            0x4B => b"\x1b[5~",
            0x4C => b"\x1b[3~",
            0x4D => cursor(app, b'F'),
            0x4E => b"\x1b[6~",
            0x4F => cursor(app, b'C'),
            0x50 => cursor(app, b'D'),
            0x51 => cursor(app, b'B'),
            0x52 => cursor(app, b'A'),
            // Keypad with NumLock off acts as navigation keys.
            0x59..=0x63 if !self.num => match k {
                0x59 => cursor(app, b'F'),
                0x5A => cursor(app, b'B'),
                0x5B => b"\x1b[6~",
                0x5C => cursor(app, b'D'),
                0x5E => cursor(app, b'C'),
                0x5F => cursor(app, b'H'),
                0x60 => cursor(app, b'A'),
                0x61 => b"\x1b[5~",
                0x62 => b"\x1b[2~",
                0x63 => b"\x1b[3~",
                _ => b"",
            },
            _ => {
                let Some(c) = self.char_for(k, layout, shift) else { return };
                let c = if ctrl {
                    match c {
                        b' ' | b'@' | b'2' => 0x00,
                        b'?' => 0x7f,
                        b'a'..=b'z' | b'A'..=b'Z' | b'[' | b'\\' | b']' | b'^' | b'_' => c & 0x1F,
                        b'3' => 0x1b,
                        b'4' => 0x1c,
                        b'5' => 0x1d,
                        b'6' => 0x1e,
                        b'7' | b'-' | b'/' => 0x1f,
                        b'8' => 0x7f,
                        _ => c,
                    }
                } else {
                    c
                };
                if alt {
                    let _ = out.push(0x1b);
                }
                let _ = out.push(c);
                return;
            }
        };
        if alt && seq.len() == 1 {
            let _ = out.push(0x1b);
        }
        let _ = out.extend_from_slice(seq);
    }

    fn char_for(&self, k: u8, layout: Layout, shift: bool) -> Option<u8> {
        let c = match k {
            0x04..=0x1D => {
                let lower = b'a' + (k - 0x04);
                return Some(if shift ^ self.caps { lower.to_ascii_uppercase() } else { lower });
            }
            0x2C => return Some(b' '),
            // Keypad (NumLock on)
            0x54 => return Some(b'/'),
            0x55 => return Some(b'*'),
            0x56 => return Some(b'-'),
            0x57 => return Some(b'+'),
            0x59..=0x61 => return Some(b'1' + (k - 0x59)),
            0x62 => return Some(b'0'),
            0x63 => return Some(b'.'),
            _ => k,
        };
        let (n, s) = match layout {
            Layout::Us => match c {
                0x1E..=0x26 => (b'1' + (c - 0x1E), b"!@#$%^&*("[(c - 0x1E) as usize]),
                0x27 => (b'0', b')'),
                0x2D => (b'-', b'_'),
                0x2E => (b'=', b'+'),
                0x2F => (b'[', b'{'),
                0x30 => (b']', b'}'),
                0x31 | 0x64 => (b'\\', b'|'),
                0x32 => (b'#', b'~'),
                0x33 => (b';', b':'),
                0x34 => (b'\'', b'"'),
                0x35 => (b'`', b'~'),
                0x36 => (b',', b'<'),
                0x37 => (b'.', b'>'),
                0x38 => (b'/', b'?'),
                _ => return None,
            },
            Layout::Jis => match c {
                0x1E..=0x26 => (b'1' + (c - 0x1E), b"!\"#$%&'()"[(c - 0x1E) as usize]),
                0x27 => (b'0', 0), // Shift+0 produces nothing on JIS
                0x2D => (b'-', b'='),
                0x2E => (b'^', b'~'),
                0x2F => (b'@', b'`'),
                0x30 => (b'[', b'{'),
                0x31 | 0x32 => (b']', b'}'),
                0x33 => (b';', b'+'),
                0x34 => (b':', b'*'),
                0x36 => (b',', b'<'),
                0x37 => (b'.', b'>'),
                0x38 => (b'/', b'?'),
                0x87 => (b'\\', b'_'), // ro
                0x89 => (b'\\', b'|'), // yen
                _ => return None,      // incl. 0x35 hankaku/zenkaku, henkan, muhenkan
            },
        };
        let c = if shift { s } else { n };
        (c != 0).then_some(c)
    }
}

fn cursor(app: bool, c: u8) -> &'static [u8] {
    match (app, c) {
        (false, b'A') => b"\x1b[A",
        (false, b'B') => b"\x1b[B",
        (false, b'C') => b"\x1b[C",
        (false, b'D') => b"\x1b[D",
        (false, b'H') => b"\x1b[H",
        (false, b'F') => b"\x1b[F",
        (true, b'A') => b"\x1bOA",
        (true, b'B') => b"\x1bOB",
        (true, b'C') => b"\x1bOC",
        (true, b'D') => b"\x1bOD",
        (true, b'H') => b"\x1bOH",
        (true, b'F') => b"\x1bOF",
        _ => b"",
    }
}

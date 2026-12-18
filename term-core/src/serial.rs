//! UART bridge settings and the escape key shared by `bridge` and `ssh`.

use core::fmt;

/// Key that leaves the bridge / ssh client and returns to the shell: Ctrl-]
/// (`~.` cannot be used: the OpenSSH client intercepts it).
pub const ESCAPE: u8 = 0x1d;
pub const ESCAPE_NAME: &str = "Ctrl-]";

/// Baud rates accepted by `bridge`.
pub const BAUD_MIN: u32 = 300;
pub const BAUD_MAX: u32 = 10_000_000;

/// Split input at the escape key: the bytes before it, and whether it was
/// present (the bytes after it are left to the caller).
pub fn split_escape(data: &[u8]) -> (&[u8], bool) {
    match data.iter().position(|&b| b == ESCAPE) {
        Some(pos) => (&data[..pos], true),
        None => (data, false),
    }
}

/// Line settings, e.g. 115200 8N1.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct LineConfig {
    pub baud: u32,
    pub data_bits: u8, // 7 or 8
    pub parity: u8,    // b'N', b'E', b'O'
    pub stop_bits: u8, // 1 or 2
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArgError<'a> {
    /// Neither a baud rate nor a frame format.
    Bad(&'a str),
    /// Baud rate outside `BAUD_MIN..=BAUD_MAX`.
    BaudRange,
}

impl LineConfig {
    pub const DEFAULT: Self = Self { baud: 115_200, data_bits: 8, parity: b'N', stop_bits: 1 };

    /// Parse a frame format such as `8N1`, `7E1`, `8N2` into `self`.
    pub fn with_format(mut self, s: &str) -> Option<Self> {
        let b = s.as_bytes();
        if b.len() != 3 {
            return None;
        }
        self.data_bits = match b[0] {
            b'7' => 7,
            b'8' => 8,
            _ => return None,
        };
        self.parity = match b[1].to_ascii_uppercase() {
            p @ (b'N' | b'E' | b'O') => p,
            _ => return None,
        };
        self.stop_bits = match b[2] {
            b'1' => 1,
            b'2' => 2,
            _ => return None,
        };
        // 7 data bits without parity is not supported by the USART word lengths.
        if self.data_bits == 7 && self.parity == b'N' {
            return None;
        }
        Some(self)
    }

    /// Apply `bridge` arguments (`[baud] [format]`, in any order) to `self`.
    pub fn with_args<'a>(mut self, args: impl Iterator<Item = &'a str>) -> Result<Self, ArgError<'a>> {
        for a in args {
            if let Ok(baud) = a.parse::<u32>() {
                self.baud = baud;
            } else if let Some(c) = self.with_format(a) {
                self = c;
            } else {
                return Err(ArgError::Bad(a));
            }
        }
        if !(BAUD_MIN..=BAUD_MAX).contains(&self.baud) {
            return Err(ArgError::BaudRange);
        }
        Ok(self)
    }
}

impl fmt::Display for LineConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}{}{}", self.baud, self.data_bits, self.parity as char, self.stop_bits)
    }
}

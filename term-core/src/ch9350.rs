//! CH9350L (lower-computer side, USB keyboard attached) UART frame parser.
//!
//! The official WCH datasheet could not be retrieved; the frame formats
//! below come from independent open-source drivers / protocol notes
//! (sjmf/kvm-serial CH9350L_PROTO.md, vhp8rc7p/esp-ch9350,
//! joetrs/ESP32_CH9350_KEY), which agree with each other:
//!
//! * state 0/1 (S0=S1=high, module default), 115200 8N1:
//!   `57 AB 88|83 LEN SER report.. CTR SUM`
//!   LEN = bytes after LEN; SUM = (CTR + sum(report)) & 0xFF;
//!   keyboard when (SER >> 4) & 3 == 1; report is 8 bytes, or 9 with a
//!   leading report ID.
//! * state 2/3/4: `57 AB 01` + 8-byte boot report, no checksum.
//! * other frames are skipped by length (0x81 descriptor dumps are long);
//!   an unknown command byte resynchronises on the next `57 AB`.

pub type Report = [u8; 8];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum St {
    Hdr0,
    Hdr1,
    Cmd,
    Len(u8),
    Body { cmd: u8, need: usize },
    Skip(usize),
}

const BODY_MAX: usize = 24;
/// Longest descriptor dump (0x81) believed. USB descriptors are a few
/// hundred bytes; a larger length is line noise, and skipping it would
/// ignore the keyboard for up to 64 KiB of input.
pub const DESC_MAX: usize = 1024;

#[derive(Default, Clone, Copy)]
pub struct Stats {
    pub reports: u32,
    pub checksum_errors: u32,
    pub resyncs: u32,
}

pub struct Parser {
    st: St,
    body: [u8; BODY_MAX],
    len: usize,
    pub stats: Stats,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    pub const fn new() -> Self {
        Self {
            st: St::Hdr0,
            body: [0; BODY_MAX],
            len: 0,
            stats: Stats { reports: 0, checksum_errors: 0, resyncs: 0 },
        }
    }

    fn start_body(&mut self, cmd: u8, need: usize) {
        self.len = 0;
        self.st = if need == 0 { St::Hdr0 } else { St::Body { cmd, need } };
    }

    fn resync(&mut self, b: u8) {
        self.stats.resyncs = self.stats.resyncs.wrapping_add(1);
        self.st = if b == 0x57 { St::Hdr1 } else { St::Hdr0 };
    }

    /// Feed one byte; returns a keyboard report when a frame completes.
    pub fn push(&mut self, b: u8) -> Option<Report> {
        match self.st {
            St::Hdr0 => {
                if b == 0x57 {
                    self.st = St::Hdr1;
                }
            }
            St::Hdr1 => {
                self.st = match b {
                    0xAB => St::Cmd,
                    0x57 => St::Hdr1,
                    _ => St::Hdr0,
                }
            }
            St::Cmd => match b {
                0x01 => self.start_body(b, 8),
                0x02 => self.start_body(b, 4),
                0x04 => self.start_body(b, 7),
                0x12 => self.start_body(b, 8),
                0x80 | 0x82 => self.start_body(b, 1),
                0x86 | 0x89 => self.start_body(b, 0),
                0x83 | 0x88 => self.st = St::Len(b),
                0x81 => self.start_body(b, 3),
                _ => self.resync(b),
            },
            St::Len(cmd) => {
                let n = usize::from(b);
                if !(3..=BODY_MAX).contains(&n) {
                    self.resync(b);
                } else {
                    self.start_body(cmd, n);
                }
            }
            St::Body { cmd, need } => {
                self.body[self.len] = b;
                self.len += 1;
                if self.len == need {
                    self.st = St::Hdr0;
                    return self.complete(cmd);
                }
            }
            St::Skip(n) => {
                self.st = if n <= 1 { St::Hdr0 } else { St::Skip(n - 1) };
            }
        }
        None
    }

    fn complete(&mut self, cmd: u8) -> Option<Report> {
        let body = &self.body[..self.len];
        match cmd {
            0x01 => {
                self.stats.reports = self.stats.reports.wrapping_add(1);
                body.try_into().ok()
            }
            0x81 => {
                // port, len_lo, len_hi, then descriptor + PID(2) + CHK(1)
                let n = usize::from(body[1]) | (usize::from(body[2]) << 8);
                if n > DESC_MAX {
                    self.stats.resyncs = self.stats.resyncs.wrapping_add(1);
                    self.st = St::Hdr0;
                } else {
                    self.st = St::Skip(n + 3);
                }
                None
            }
            0x83 | 0x88 => {
                let ser = body[0];
                let report = &body[1..body.len() - 2];
                let ctr = body[body.len() - 2];
                let sum = body[body.len() - 1];
                let calc = report.iter().fold(ctr, |a, &x| a.wrapping_add(x));
                if calc != sum {
                    self.stats.checksum_errors = self.stats.checksum_errors.wrapping_add(1);
                    return None;
                }
                if (ser >> 4) & 3 != 1 {
                    return None; // not a keyboard (mouse etc.)
                }
                let report = match report.len() {
                    8 => report,
                    9 => &report[1..], // leading report ID
                    _ => return None,
                };
                self.stats.reports = self.stats.reports.wrapping_add(1);
                report.try_into().ok()
            }
            _ => None,
        }
    }
}

//! `ping` command: arguments and round-trip statistics.

use core::fmt;

use crate::settings::HOST_MAX;

pub const DEFAULT_COUNT: u16 = 4;
pub const COUNT_MAX: u16 = 1000;
pub const USAGE: &str = "usage: ping [-c count] <host|address>";

/// Parsed command line.
#[derive(Debug, PartialEq, Eq)]
pub struct Args<'a> {
    pub host: &'a str,
    pub count: u16,
}

/// `[-c count] host`; the option may also follow the host.
pub fn parse<'a>(mut args: impl Iterator<Item = &'a str>) -> Result<Args<'a>, &'static str> {
    let mut host = None;
    let mut count = DEFAULT_COUNT;
    while let Some(a) = args.next() {
        match a {
            "-c" => {
                count = args
                    .next()
                    .and_then(|c| c.parse().ok())
                    .filter(|c| (1..=COUNT_MAX).contains(c))
                    .ok_or("-c needs a count (1-1000)")?
            }
            _ if a.starts_with('-') => return Err("unknown option"),
            _ if host.is_some() => return Err("only one host, please"),
            _ if a.len() > HOST_MAX => return Err("host name too long"),
            _ => host = Some(a),
        }
    }
    Ok(Args { host: host.ok_or("missing host")?, count })
}

/// Results of the requests so far. `Display` gives the closing summary.
#[derive(Default)]
pub struct Stats {
    sent: u32,
    received: u32,
    min_us: u64,
    max_us: u64,
    sum_us: u64,
}

impl Stats {
    /// Count one finished request: its round-trip time, or None if lost.
    pub fn add(&mut self, rtt_us: Option<u64>) {
        self.sent += 1;
        let Some(us) = rtt_us else { return };
        self.min_us = if self.received == 0 { us } else { self.min_us.min(us) };
        self.max_us = self.max_us.max(us);
        self.sum_us += us;
        self.received += 1;
    }
}

impl fmt::Display for Stats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let loss = ((self.sent - self.received) * 100).checked_div(self.sent).unwrap_or(0);
        write!(f, "{} sent, {} received, {}% loss", self.sent, self.received, loss)?;
        if let Some(avg) = self.sum_us.checked_div(u64::from(self.received)) {
            write!(f, "\nround trip min/avg/max = {}/{}/{} ms", Ms(self.min_us), Ms(avg), Ms(self.max_us))?;
        }
        Ok(())
    }
}

/// Microseconds shown as milliseconds with two decimals.
pub struct Ms(pub u64);

impl fmt::Display for Ms {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:02}", self.0 / 1000, self.0 % 1000 / 10)
    }
}

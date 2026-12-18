//! SNTP (RFC 4330) packets, clock offset maths and calendar/time-zone
//! helpers. Hardware independent; the network task is in src/clock.rs.

use core::fmt;

/// Seconds from 1900-01-01 (NTP epoch) to 1970-01-01 (Unix epoch).
const NTP_UNIX_OFFSET: u64 = 2_208_988_800;
pub const PACKET_LEN: usize = 48;
pub const PORT: u16 = 123;

/// Times before this (2024-01-01) are treated as bogus.
pub const MIN_VALID_UNIX: i64 = 1_704_067_200;

/// Client request. `nonce` goes into the transmit timestamp; the server
/// echoes it as the origin timestamp, which ties the reply to the request.
pub fn request(nonce: u64) -> [u8; PACKET_LEN] {
    let mut p = [0u8; PACKET_LEN];
    p[0] = 0x23; // LI 0, version 4, mode 3 (client)
    p[40..48].copy_from_slice(&nonce.to_be_bytes());
    p
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Reply {
    pub stratum: u8,
    /// Server receive / transmit times, Unix microseconds.
    pub recv_us: i64,
    pub xmit_us: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Short,
    NotServer,
    Unsynchronized,
    KissOfDeath,
    WrongOrigin,
    BadTime,
}

impl Error {
    pub fn as_str(self) -> &'static str {
        match self {
            Error::Short => "short packet",
            Error::NotServer => "not a server reply",
            Error::Unsynchronized => "server not synchronized",
            Error::KissOfDeath => "server refused (kiss-o'-death)",
            Error::WrongOrigin => "reply does not match request",
            Error::BadTime => "implausible time",
        }
    }
}

fn ts(p: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(p[at..at + 8].try_into().unwrap())
}

pub fn parse(p: &[u8], nonce: u64) -> Result<Reply, Error> {
    if p.len() < PACKET_LEN {
        return Err(Error::Short);
    }
    if p[0] & 7 != 4 {
        return Err(Error::NotServer);
    }
    if ts(p, 24) != nonce {
        return Err(Error::WrongOrigin);
    }
    let stratum = p[1];
    if stratum == 0 {
        return Err(Error::KissOfDeath);
    }
    if p[0] >> 6 == 3 || stratum > 15 {
        return Err(Error::Unsynchronized);
    }
    let (recv, xmit) = (ts(p, 32), ts(p, 40));
    if recv == 0 || xmit == 0 {
        return Err(Error::BadTime);
    }
    let valid = |t| ntp_to_unix_us(t).filter(|us| *us >= MIN_VALID_UNIX * 1_000_000);
    // Both server times go into the offset, so both must be plausible.
    match (valid(recv), valid(xmit)) {
        (Some(recv_us), Some(xmit_us)) => Ok(Reply { stratum, recv_us, xmit_us }),
        _ => Err(Error::BadTime),
    }
}

/// NTP timestamp -> Unix microseconds. Era 1 (from 2036-02-07) is assumed
/// for second counts below 2^31, so this works until 2104.
/// None for times before 1970 (not representable here).
pub fn ntp_to_unix_us(t: u64) -> Option<i64> {
    let secs = t >> 32;
    let secs = if secs < 0x8000_0000 { secs + (1 << 32) } else { secs };
    let frac_us = ((t & 0xFFFF_FFFF) * 1_000_000) >> 32;
    let unix = secs.checked_sub(NTP_UNIX_OFFSET)?;
    Some((unix * 1_000_000 + frac_us) as i64)
}

/// Clock offset (Unix time minus local time) and round-trip delay, from
/// local send/receive times t1/t4 and server receive/transmit times t2/t3,
/// all in microseconds.
pub fn offset(t1: i64, t2: i64, t3: i64, t4: i64) -> (i64, i64) {
    let offset = ((t2 - t1) + (t3 - t4)) / 2;
    let delay = ((t4 - t1) - (t3 - t2)).max(0);
    (offset, delay)
}

// ---------------------------------------------------------------- calendar

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DateTime {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    /// 0 = Sunday
    pub weekday: u8,
}

impl DateTime {
    /// Civil date/time from Unix seconds (H. Hinnant's days-to-civil).
    pub fn from_unix(secs: i64) -> Self {
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
        let year = (yoe + era * 400 + i64::from(month <= 2)) as i32;
        Self {
            year,
            month,
            day,
            hour: (sod / 3600) as u8,
            minute: (sod / 60 % 60) as u8,
            second: (sod % 60) as u8,
            weekday: (days + 4).rem_euclid(7) as u8,
        }
    }
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// Local time for display: Unix seconds + UTC offset in minutes.
pub struct LocalTime {
    pub unix: i64,
    pub tz_min: i16,
}

impl fmt::Display for LocalTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let d = DateTime::from_unix(self.unix + i64::from(self.tz_min) * 60);
        write!(
            f,
            "{:04}-{:02}-{:02} ({}) {:02}:{:02}:{:02} {}",
            d.year,
            d.month,
            d.day,
            WEEKDAYS[usize::from(d.weekday)],
            d.hour,
            d.minute,
            d.second,
            TzOffset(self.tz_min)
        )
    }
}

/// UTC offset formatted as "+09:00".
pub struct TzOffset(pub i16);

impl fmt::Display for TzOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { '-' } else { '+' };
        let m = self.0.unsigned_abs();
        write!(f, "{}{:02}:{:02}", sign, m / 60, m % 60)
    }
}

/// Parse a UTC offset: "+09:00", "-05:30", "+9", "+0930", "UTC", "0".
/// Range -12:00 .. +14:00.
pub fn parse_tz(s: &str) -> Result<i16, &'static str> {
    const ERR: &str = "use +HH:MM (e.g. +09:00, -05:00) or UTC";
    if s.eq_ignore_ascii_case("utc") || s.eq_ignore_ascii_case("z") || s == "0" {
        return Ok(0);
    }
    let (neg, rest) = match s.as_bytes().first() {
        Some(b'+') => (false, &s[1..]),
        Some(b'-') => (true, &s[1..]),
        _ => return Err(ERR),
    };
    let (h, m) = match rest.split_once(':') {
        Some((h, m)) => (h, m),
        None if rest.len() == 4 && rest.is_char_boundary(2) => rest.split_at(2),
        None => (rest, "0"),
    };
    let digits = |x: &str| !x.is_empty() && x.len() <= 2 && x.bytes().all(|b| b.is_ascii_digit());
    if !digits(h) || !digits(m) {
        return Err(ERR);
    }
    let (h, m): (i16, i16) = (h.parse().map_err(|_| ERR)?, m.parse().map_err(|_| ERR)?);
    if m >= 60 {
        return Err(ERR);
    }
    let total = h * 60 + m;
    let total = if neg { -total } else { total };
    if !(-720..=840).contains(&total) {
        return Err("offset must be between -12:00 and +14:00");
    }
    Ok(total)
}

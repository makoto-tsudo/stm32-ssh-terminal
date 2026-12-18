use term_core::sntp::{self, DateTime, Error, LocalTime, TzOffset};

const NTP_UNIX: u64 = 2_208_988_800;

fn reply(nonce: u64, li_vn_mode: u8, stratum: u8, unix_secs: u64) -> [u8; 48] {
    let mut p = [0u8; 48];
    p[0] = li_vn_mode;
    p[1] = stratum;
    p[24..32].copy_from_slice(&nonce.to_be_bytes());
    let ts = ((unix_secs + NTP_UNIX) & 0xFFFF_FFFF) << 32 | 0x8000_0000;
    p[32..40].copy_from_slice(&ts.to_be_bytes());
    p[40..48].copy_from_slice(&ts.to_be_bytes());
    p
}

#[test]
fn request_carries_nonce() {
    let r = sntp::request(0x1122_3344_5566_7788);
    assert_eq!(r[0] & 7, 3);
    assert_eq!(&r[40..48], &0x1122_3344_5566_7788u64.to_be_bytes());
}

#[test]
fn parse_good_reply() {
    let t = 1_797_552_000; // 2026-12-18
    let r = sntp::parse(&reply(42, 0x24, 2, t), 42).unwrap();
    assert_eq!(r.stratum, 2);
    assert_eq!(r.xmit_us, t as i64 * 1_000_000 + 500_000);
}

#[test]
fn parse_errors() {
    let t = 1_797_552_000;
    assert_eq!(sntp::parse(&[0; 10], 1), Err(Error::Short));
    assert_eq!(sntp::parse(&reply(1, 0x23, 2, t), 1), Err(Error::NotServer));
    assert_eq!(sntp::parse(&reply(1, 0x24, 2, t), 2), Err(Error::WrongOrigin));
    assert_eq!(sntp::parse(&reply(1, 0x24, 0, t), 1), Err(Error::KissOfDeath));
    assert_eq!(sntp::parse(&reply(1, 0xE4, 2, t), 1), Err(Error::Unsynchronized));
    assert_eq!(sntp::parse(&reply(1, 0x24, 2, 1_600_000_000), 1), Err(Error::BadTime));
}

#[test]
fn era1_timestamps() {
    // 2040-01-01 is past the NTP era rollover (2036-02-07).
    let t = 2_208_988_800u64;
    let ntp = ((t + NTP_UNIX) & 0xFFFF_FFFF) << 32;
    assert_eq!(sntp::ntp_to_unix_us(ntp), Some(t as i64 * 1_000_000));
}

#[test]
fn offset_and_delay() {
    assert_eq!(sntp::offset(1000, 6000, 6100, 1300), (4900, 200));
}

#[test]
fn calendar() {
    let d = DateTime::from_unix(0);
    assert_eq!((d.year, d.month, d.day, d.weekday), (1970, 1, 1, 4));
    let d = DateTime::from_unix(951_782_400); // 2000-02-29
    assert_eq!((d.year, d.month, d.day, d.weekday), (2000, 2, 29, 2));
    let d = DateTime::from_unix(1_797_605_585);
    assert_eq!((d.year, d.month, d.day, d.hour, d.minute, d.second), (2026, 12, 18, 14, 53, 5));
}

#[test]
fn local_time_display() {
    let s = LocalTime { unix: 1_797_552_185, tz_min: 540 }.to_string();
    assert_eq!(s, "2026-12-18 (Fri) 09:03:05 +09:00");
    assert_eq!(TzOffset(-330).to_string(), "-05:30");
}

#[test]
fn timezone_parsing() {
    assert_eq!(sntp::parse_tz("+09:00"), Ok(540));
    assert_eq!(sntp::parse_tz("-05:30"), Ok(-330));
    assert_eq!(sntp::parse_tz("+9"), Ok(540));
    assert_eq!(sntp::parse_tz("+0930"), Ok(570));
    assert_eq!(sntp::parse_tz("UTC"), Ok(0));
    assert_eq!(sntp::parse_tz("+14:00"), Ok(840));
    for bad in ["9", "+15:00", "-12:30", "+09:60", "+", "+abc"] {
        assert!(sntp::parse_tz(bad).is_err(), "{bad}");
    }
}

#[test]
fn pre_1970_timestamps_are_rejected() {
    let mut p = reply(7, 0x24, 2, 1_700_000_000);
    // Receive time in 1969 (second count 0x83AA7E00), transmit time fine.
    p[32..40].copy_from_slice(&(0x83AA_7E00u64 << 32).to_be_bytes());
    assert_eq!(sntp::parse(&p, 7), Err(Error::BadTime));
    assert_eq!(sntp::ntp_to_unix_us(0x8000_0000u64 << 32), None);
}

#[test]
fn bogus_receive_time_is_rejected() {
    let mut p = reply(7, 0x24, 2, 1_700_000_000);
    p[32..40].copy_from_slice(&(((1_000u64 + NTP_UNIX) << 32).to_be_bytes()));
    assert_eq!(sntp::parse(&p, 7), Err(Error::BadTime));
}

#[test]
fn tz_rejects_non_ascii() {
    assert!(sntp::parse_tz("+1é1").is_err());
}

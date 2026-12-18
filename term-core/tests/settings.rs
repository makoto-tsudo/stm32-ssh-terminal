use core::net::Ipv4Addr;

use heapless::{String, Vec};
use term_core::netcfg::StaticIp;
use term_core::settings::*;

fn hex(b: &[u8]) -> String<128> {
    let mut s = String::new();
    for x in b {
        use core::fmt::Write;
        write!(s, "{x:02x}").unwrap();
    }
    s
}

#[test]
fn pbkdf2_test_vectors() {
    // RFC 6070-style vectors for PBKDF2-HMAC-SHA256.
    assert_eq!(
        hex(&pbkdf2(b"password", b"salt", 1)).as_str(),
        "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
    );
    assert_eq!(
        hex(&pbkdf2(b"password", b"salt", 2)).as_str(),
        "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
    );
    assert_eq!(
        hex(&pbkdf2(b"password", b"salt", 4096)).as_str(),
        "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"
    );
}

#[test]
fn password_hash_verify() {
    let h = PwHash::with_salt("correct horse", [7; 16]);
    assert!(h.verify("correct horse"));
    assert!(!h.verify("correct horsE"));
}

fn sample() -> Settings {
    let mut s = Settings::new_default([9; 32]);
    s.password = Some(PwHash { salt: [1; 16], iterations: 3, hash: [2; 32] });
    s.password_auth = false;
    s.auth_keys.push(AuthKey { key: [3; 32], comment: String::try_from("me@pc").unwrap() }).unwrap();
    s.known_hosts.push(KnownHost { host: String::try_from("Server").unwrap(), port: 2222, key: [4; 32] }).unwrap();
    s.kbd_jis = false;
    let mut dns = Vec::new();
    dns.push(Ipv4Addr::new(8, 8, 8, 8)).unwrap();
    s.ip = Some(StaticIp { addr: Ipv4Addr::new(192, 168, 1, 50), prefix: 24, gateway: Some(Ipv4Addr::new(192, 168, 1, 1)), dns });
    s.hostname = String::try_from("term1").unwrap();
    s.ntp_enabled = false;
    s.ntp_server = String::try_from("10.0.0.1").unwrap();
    s.tz_min = -330;
    s
}

#[test]
fn record_round_trip() {
    let s = sample();
    let mut rec = [0u8; RECORD_MAX];
    let n = encode_record(&s, &mut rec).unwrap();
    assert_eq!(n % FLASH_WORD, 0);
    assert!(rec[n..].iter().all(|&b| b == 0xFF));
    assert_eq!(decode_record(&rec), Ok(s));
}

#[test]
fn record_errors() {
    let mut rec = [0xFFu8; RECORD_MAX];
    assert_eq!(decode_record(&rec), Err(RecordError::Missing));
    encode_record(&sample(), &mut rec).unwrap();
    rec[25] ^= 1;
    assert_eq!(decode_record(&rec), Err(RecordError::Checksum));
    let mut rec = [0u8; RECORD_MAX];
    encode_record(&sample(), &mut rec).unwrap();
    rec[8..12].copy_from_slice(&5000u32.to_le_bytes());
    assert_eq!(decode_record(&rec), Err(RecordError::Corrupt));
}

#[test]
fn older_shorter_payload_gets_defaults() {
    // A payload written before kbd/ip/hostname/ntp/tz existed.
    let s = sample();
    let mut buf = [0u8; RECORD_MAX];
    let full = encode_payload(&s, &mut buf).unwrap();
    let tail = 1 + (1 + 4 + 1 + 1 + 4 + 1 + 4) + (1 + 5) + 1 + (1 + 8) + 2;
    let old = decode_payload(&buf[..full - tail]).unwrap();
    assert_eq!(old.auth_keys, s.auth_keys);
    assert_eq!(old.known_hosts, s.known_hosts);
    assert!(old.kbd_jis);
    assert_eq!(old.ip, None);
    assert_eq!(old.hostname.as_str(), DEFAULT_HOSTNAME);
    assert!(old.ntp_enabled);
    assert_eq!(old.ntp_server.as_str(), DEFAULT_NTP_SERVER);
    assert_eq!(old.tz_min, DEFAULT_TZ_MIN);
}

#[test]
fn invalid_stored_values_fall_back() {
    let mut s = sample();
    s.hostname = String::try_from("bad_name").unwrap();
    s.tz_min = 900;
    let mut rec = [0u8; RECORD_MAX];
    encode_record(&s, &mut rec).unwrap();
    let d = decode_record(&rec).unwrap();
    assert_eq!(d.hostname.as_str(), DEFAULT_HOSTNAME);
    assert_eq!(d.tz_min, DEFAULT_TZ_MIN);
}

#[test]
fn lookups() {
    let s = sample();
    assert!(s.is_authorized(&[3; 32]));
    assert!(!s.is_authorized(&[4; 32]));
    assert!(s.known_host("server", 2222).is_some());
    assert!(s.known_host("server", 22).is_none());
}

#[test]
fn programmed_length() {
    assert_eq!(programmed_len(&[0xFF; 64]), 0);
    let mut a = [0xFF; 128];
    a[0] = 0;
    assert_eq!(programmed_len(&a), 32);
    a[32] = 1;
    assert_eq!(programmed_len(&a), 64);
    a[127] = 0;
    assert_eq!(programmed_len(&a), 128);
    // A real record keeps everything that encode_record wrote.
    let mut rec = [0u8; RECORD_MAX];
    let n = encode_record(&sample(), &mut rec).unwrap();
    assert!(programmed_len(&rec) <= n);
    assert_eq!(decode_record(&rec[..programmed_len(&rec)].iter().copied().chain(core::iter::repeat(0xFF)).take(RECORD_MAX).collect::<std::vec::Vec<u8>>()), Ok(sample()));
}

#[test]
fn huge_length_field_is_corrupt() {
    let mut rec = [0u8; RECORD_MAX];
    encode_record(&sample(), &mut rec).unwrap();
    rec[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(decode_record(&rec), Err(RecordError::Corrupt));
}

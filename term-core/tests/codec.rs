use heapless::String;
use term_core::codec;

#[test]
fn base64_round_trip() {
    for data in [&b""[..], b"f", b"fo", b"foo", b"foob", b"fooba", b"foobar"] {
        let mut s: String<16> = String::new();
        assert!(codec::base64_encode(data, true, &mut s));
        let mut out = [0u8; 16];
        let n = codec::base64_decode(&s, &mut out).unwrap();
        assert_eq!(&out[..n], data);
    }
    let mut s: String<16> = String::new();
    codec::base64_encode(b"foobar", true, &mut s);
    assert_eq!(s.as_str(), "Zm9vYmFy");
}

#[test]
fn base64_overflow_reports_false() {
    let mut s: String<4> = String::new();
    assert!(!codec::base64_encode(b"foobar", true, &mut s));
}

#[test]
fn openssh_pubkey_round_trip() {
    let key = [7u8; 32];
    let line = codec::openssh_pubkey_line(&key, "me@host");
    assert!(line.starts_with("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI"));
    let (k, comment) = codec::parse_openssh_pubkey(&line).unwrap();
    assert_eq!((k, comment), (key, "me@host"));
    assert!(codec::parse_openssh_pubkey("ssh-rsa AAAA x").is_err());
}

#[test]
fn base64_is_strict() {
    let mut out = [0u8; 8];
    assert_eq!(codec::base64_decode("aGk=", &mut out), Some(2));
    assert_eq!(codec::base64_decode("aGk", &mut out), Some(2));
    assert_eq!(codec::base64_decode("aGk=x", &mut out), None); // data after padding
    assert_eq!(codec::base64_decode("aGkx=", &mut out), None); // wrong padding length
    assert_eq!(codec::base64_decode("aGkxa", &mut out), None); // 1 char left over
    assert_eq!(codec::base64_decode("aGl=", &mut out), None); // stray bits
}

#[test]
fn pubkey_fields_may_use_tabs_and_runs_of_spaces() {
    let key = [7u8; 32];
    let line = codec::openssh_pubkey_line(&key, "");
    let b64 = line.as_str().split(' ').nth(1).unwrap();
    let pasted = format!("ssh-ed25519\t {b64}   me@host ");
    let (k, comment) = codec::parse_openssh_pubkey(&pasted).unwrap();
    assert_eq!((k, comment), (key, "me@host"));
}

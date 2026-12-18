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

use term_core::serial::{ArgError, ESCAPE, LineConfig, split_escape};

#[test]
fn escape_split() {
    assert_eq!(split_escape(b"abc"), (&b"abc"[..], false));
    assert_eq!(split_escape(&[b'a', ESCAPE, b'b']), (&b"a"[..], true));
    assert_eq!(split_escape(&[ESCAPE]), (&b""[..], true));
}

#[test]
fn formats() {
    let d = LineConfig::DEFAULT;
    assert_eq!(d.to_string(), "115200 8N1");
    assert_eq!(d.with_format("7e1").unwrap().to_string(), "115200 7E1");
    assert_eq!(d.with_format("8N2").unwrap().stop_bits, 2);
    // The H7 USART has a 7-bit word length, so 7N1 works too.
    assert_eq!(d.with_format("7N1").unwrap().to_string(), "115200 7N1");
    for bad in ["9N1", "8X1", "8N3", "8N", "8N11"] {
        assert!(d.with_format(bad).is_none(), "{bad}");
    }
}

#[test]
fn bridge_args() {
    let d = LineConfig::DEFAULT;
    let c = d.with_args("9600 8E1".split_whitespace()).unwrap();
    assert_eq!(c.to_string(), "9600 8E1");
    let c = d.with_args("7O1 57600".split_whitespace()).unwrap();
    assert_eq!(c.to_string(), "57600 7O1");
    assert_eq!(d.with_args("fast".split_whitespace()), Err(ArgError::Bad("fast")));
    assert_eq!(d.with_args("299".split_whitespace()), Err(ArgError::BaudRange));
    assert_eq!(d.with_args("10000001".split_whitespace()), Err(ArgError::BaudRange));
    assert_eq!(d.with_args(core::iter::empty()), Ok(d));
}

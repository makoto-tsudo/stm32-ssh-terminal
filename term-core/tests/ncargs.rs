use term_core::ncargs::{Args, Mode, parse};

fn p(s: &str) -> Result<Args<'_>, &'static str> {
    parse(s.split_whitespace())
}

#[test]
fn valid_forms() {
    let args = |mode, port, udp, crlf| Ok(Args { mode, port, udp, crlf });
    assert_eq!(p("pi 80"), args(Mode::Connect("pi"), 80, false, false));
    assert_eq!(p("-u pi 5000"), args(Mode::Connect("pi"), 5000, true, false));
    assert_eq!(p("-C pi 80"), args(Mode::Connect("pi"), 80, false, true));
    assert_eq!(p("-z pi 22"), args(Mode::Check("pi"), 22, false, false));
    assert_eq!(p("pi 22 -z"), args(Mode::Check("pi"), 22, false, false));
    assert_eq!(p("-l 5000"), args(Mode::Listen, 5000, false, false));
    assert_eq!(p("-l -p 5000"), args(Mode::Listen, 5000, false, false));
    assert_eq!(p("-luC 5000"), args(Mode::Listen, 5000, true, true));
    // Only the board's own services are refused.
    assert!(p("-l -u 22").is_ok());
    assert!(p("-l 68").is_ok());
}

#[test]
fn errors() {
    for bad in [
        "", "pi", "-l", "-u", "-", "pi 0", "pi 65536", "pi x", "-x pi 80", "a b 80", "-l pi 80", "-p pi 80", "-z -u pi 80",
        "-z -l 80", "-l 22", "-l -u 68",
    ] {
        assert!(p(bad).is_err(), "{bad:?}");
    }
    assert!(p(&format!("{} 80", "h".repeat(65))).is_err());
}

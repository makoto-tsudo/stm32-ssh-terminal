use term_core::ping::{Args, COUNT_MAX, DEFAULT_COUNT, Ms, Stats, parse};

fn p(s: &str) -> Result<Args<'_>, &'static str> {
    parse(s.split_whitespace())
}

#[test]
fn arguments() {
    assert_eq!(p("10.0.0.1"), Ok(Args { host: "10.0.0.1", count: DEFAULT_COUNT }));
    assert_eq!(p("-c 10 pi"), Ok(Args { host: "pi", count: 10 }));
    assert_eq!(p("pi -c 1"), Ok(Args { host: "pi", count: 1 }));
    assert_eq!(p("-c 1000 pi"), Ok(Args { host: "pi", count: COUNT_MAX }));
    for bad in ["", "-c", "-c 5", "-c 0 pi", "-c 1001 pi", "-c x pi", "-c -1 pi", "-t pi", "a b"] {
        assert!(p(bad).is_err(), "{bad:?}");
    }
    assert!(p(&"h".repeat(64)).is_ok());
    assert!(p(&"h".repeat(65)).is_err());
}

#[test]
fn milliseconds() {
    assert_eq!(Ms(0).to_string(), "0.00");
    assert_eq!(Ms(1_059).to_string(), "1.05");
    assert_eq!(Ms(1_234_567).to_string(), "1234.56");
}

#[test]
fn statistics() {
    let mut s = Stats::default();
    assert_eq!(s.to_string(), "0 sent, 0 received, 0% loss");
    s.add(None);
    assert_eq!(s.to_string(), "1 sent, 0 received, 100% loss");
    s.add(Some(3_000));
    s.add(Some(1_000));
    s.add(Some(2_000));
    assert_eq!(s.to_string(), "4 sent, 3 received, 25% loss\nround trip min/avg/max = 1.00/2.00/3.00 ms");
}

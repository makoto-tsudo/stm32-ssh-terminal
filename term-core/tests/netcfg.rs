use term_core::netcfg::{parse, validate_hostname};

fn p(s: &str) -> Result<String, &'static str> {
    parse(s.split_whitespace()).map(|i| i.to_string())
}

#[test]
fn valid_forms() {
    let full = "192.168.1.50/24 gw 192.168.1.1 dns 8.8.8.8,1.1.1.1";
    assert_eq!(p(full).as_deref(), Ok(full));
    assert_eq!(p("10.0.0.5/8").as_deref(), Ok("10.0.0.5/8"));
    assert_eq!(p("192.168.1.50/255.255.255.0").as_deref(), Ok("192.168.1.50/24"));
    assert_eq!(
        p("192.168.1.50/24 dns 8.8.8.8 dns 1.1.1.1").as_deref(),
        Ok("192.168.1.50/24 dns 8.8.8.8,1.1.1.1")
    );
    assert!(p("192.168.1.50/32").is_ok());
}

#[test]
fn invalid_forms() {
    for s in [
        "192.168.1.50",
        "192.168.1.256/24",
        "192.168.1.50/33",
        "192.168.1.50/0",
        "192.168.1.50/255.0.255.0",
        "192.168.1.0/24",
        "192.168.1.255/24",
        "192.168.1.50/24 gw 192.168.2.1",
        "192.168.1.50/24 gw 192.168.1.50",
        "192.168.1.50/24 dns 1.1.1.1,2.2.2.2,3.3.3.3,4.4.4.4",
        "192.168.1.50/24 foo 1.1.1.1",
        "192.168.1.50/24 gw",
        "224.0.0.1/24",
    ] {
        assert!(p(s).is_err(), "{s} should be rejected");
    }
}

#[test]
fn hostnames() {
    for ok in ["h753-ssh", "a", "A1", "x".repeat(32).as_str()] {
        assert!(validate_hostname(ok).is_ok(), "{ok}");
    }
    for bad in ["", "-a", "a-", "a.b", "a_b", "123", "x".repeat(33).as_str(), "日本"] {
        assert!(validate_hostname(bad).is_err(), "{bad}");
    }
}

#[test]
fn gateway_cannot_be_network_or_broadcast() {
    assert!(p("192.168.1.50/24 gw 192.168.1.255").is_err());
    assert!(p("192.168.1.50/24 gw 192.168.1.0").is_err());
    assert!(p("192.168.1.50/24 gw 192.168.1.1").is_ok());
    assert!(p("10.0.0.1/31 gw 10.0.0.0").is_ok()); // /31 has no network address
}

#[test]
fn destinations() {
    let check = |cfg: &str, to: &str| parse(cfg.split_whitespace()).unwrap().check_destination(to.parse().unwrap());
    let lan = "192.168.1.50/24";
    assert!(check(lan, "192.168.1.1").is_ok());
    for bad in ["192.168.1.50", "192.168.1.0", "192.168.1.255", "0.0.0.0", "127.0.0.1", "224.0.0.1", "255.255.255.255"] {
        assert!(check(lan, bad).is_err(), "{bad}");
    }
    // Outside the subnet: only through a gateway.
    assert!(check(lan, "8.8.8.8").is_err());
    assert!(check("192.168.1.50/24 gw 192.168.1.1", "8.8.8.8").is_ok());
    let broadcast = |a: &str| parse(lan.split_whitespace()).unwrap().is_broadcast(a.parse().unwrap());
    assert!(broadcast("192.168.1.255") && broadcast("255.255.255.255"));
    assert!(!broadcast("192.168.1.0") && !broadcast("192.168.2.255"));
    // A /31 has no network or broadcast address.
    assert!(check("10.0.0.0/31", "10.0.0.1").is_ok());
}

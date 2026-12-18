use term_core::sshargs::parse;

fn p(s: &str) -> Result<(String, String, u16, String), &'static str> {
    parse(s.split_whitespace(), "admin").map(|t| (t.user.into(), t.host.into(), t.port, t.command.as_str().into()))
}

#[test]
fn destinations() {
    assert_eq!(p("host"), Ok(("admin".into(), "host".into(), 22, "".into())));
    assert_eq!(p("bob@10.0.0.1"), Ok(("bob".into(), "10.0.0.1".into(), 22, "".into())));
    assert_eq!(p("-p 2222 -l carol h"), Ok(("carol".into(), "h".into(), 2222, "".into())));
    assert_eq!(p("h uname -a"), Ok(("admin".into(), "h".into(), 22, "uname -a".into())));
    // Like OpenSSH: the last '@' separates the host.
    assert_eq!(p("me@corp.example@h"), Ok(("me@corp.example".into(), "h".into(), 22, "".into())));
}

#[test]
fn errors() {
    assert!(p("").is_err());
    assert!(p("-p").is_err());
    assert!(p("-p x h").is_err());
    assert!(p("-x h").is_err());
    assert!(p("@h").is_err());
    assert!(p("u@").is_err());
    assert!(p(&"h".repeat(65)).is_err());
    assert!(p(&format!("h {}", "x".repeat(129))).is_err());
}

#[test]
fn port_zero_is_rejected() {
    assert!(parse(["-p", "0", "host"].into_iter(), "me").is_err());
}

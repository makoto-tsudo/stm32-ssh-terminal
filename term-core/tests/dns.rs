use term_core::dns::{Data, Query, Reply};

/// Reply to `q` with `flags` (second and third header word byte) and
/// `count` answer records in `records`.
fn reply(q: &Query, flags: [u8; 2], count: u8, records: &[u8]) -> Vec<u8> {
    let mut m = q.as_bytes().to_vec();
    m[2] = 0x80 | flags[0];
    m[3] = flags[1];
    m[7] = count;
    m.extend_from_slice(records);
    m
}

fn show(r: &Reply<'_>) -> Vec<String> {
    r.answers()
        .map(|r| match r.data {
            Data::Address(a) => format!("{} A {a}", r.name),
            Data::Alias(n) => format!("{} CNAME {n}", r.name),
            Data::Name(n) => format!("{} PTR {n}", r.name),
        })
        .collect()
}

#[test]
fn queries() {
    let q = Query::address(0x1234, "a.example.").unwrap();
    assert_eq!(q.as_bytes(), b"\x12\x34\x01\0\0\x01\0\0\0\0\0\0\x01a\x07example\0\0\x01\0\x01");
    let q = Query::reverse(1, "192.168.1.20".parse().unwrap()).unwrap();
    assert_eq!(&q.as_bytes()[12..], b"\x0220\x011\x03168\x03192\x07in-addr\x04arpa\0\0\x0c\0\x01");
    for bad in ["", ".", "a..b", ".a", "日本.jp", &"a".repeat(64), &format!("{}b", "a.".repeat(127))] {
        assert!(Query::address(1, bad).is_err(), "{bad:?}");
    }
    assert!(Query::address(1, &"a".repeat(63)).is_ok());
    assert!(Query::address(1, &format!("{}a", "a.".repeat(126))).is_ok());
}

#[test]
fn alias_and_addresses() {
    let q = Query::address(7, "www.ex").unwrap();
    // www.ex CNAME h.ex ("h" + pointer to "ex"), a TXT record, h.ex A (x2).
    let records = b"\xc0\x0c\0\x05\0\x01\0\0\0\x3c\0\x04\x01h\xc0\x10\
        \xc0\x0c\0\x10\0\x01\0\0\0\x3c\0\x02\x01x\
        \xc0\x24\0\x01\0\x01\0\0\0\x3c\0\x04\x0a\0\0\x01\
        \xc0\x24\0\x01\0\x01\0\0\0\x3c\0\x04\x0a\0\0\x02";
    let m = reply(&q, [1, 0x80], 4, records);
    let r = q.reply(&m).unwrap();
    assert_eq!(r.error(), None);
    assert!(!r.truncated());
    assert_eq!(show(&r), ["www.ex CNAME h.ex", "h.ex A 10.0.0.1", "h.ex A 10.0.0.2"]);
}

#[test]
fn reverse_name() {
    let q = Query::reverse(7, "10.0.0.1".parse().unwrap()).unwrap();
    let m = reply(&q, [1, 0x80], 1, b"\xc0\x0c\0\x0c\0\x01\0\0\0\x3c\0\x07\x02p\x1b\x02ex\0");
    // Control characters do not reach the terminal.
    assert_eq!(show(&q.reply(&m).unwrap()), ["1.0.0.10.in-addr.arpa PTR p?.ex"]);
}

#[test]
fn errors_and_strangers() {
    let q = Query::address(7, "www.ex").unwrap();
    let m = reply(&q, [3, 0x83], 0, b"");
    let r = q.reply(&m).unwrap();
    assert!(r.error().unwrap().contains("NXDOMAIN"));
    assert!(r.truncated());
    // Servers may change the case of the name.
    assert!(q.reply(&reply(&Query::address(7, "WWW.ex").unwrap(), [1, 0], 0, b"")).is_some());
    // The query itself, another id, another name, cut short.
    assert!(q.reply(q.as_bytes()).is_none());
    assert!(q.reply(&reply(&Query::address(8, "www.ex").unwrap(), [1, 0], 0, b"")).is_none());
    assert!(q.reply(&reply(&Query::address(7, "xxx.ex").unwrap(), [1, 0], 0, b"")).is_none());
    for n in 0..q.as_bytes().len() {
        assert!(q.reply(&m[..n]).is_none());
    }
}

#[test]
fn malformed_replies_end() {
    let q = Query::address(7, "www.ex").unwrap();
    let base = q.as_bytes().len() as u8;
    // An alias whose name points at itself, and one that loops via a label.
    for target in [&[0xc0, base + 12][..], &[1, b'a', 0xc0, base + 12][..]] {
        let mut rec = vec![0xc0, 0x0c, 0, 5, 0, 1, 0, 0, 0, 0, 0, target.len() as u8];
        rec.extend_from_slice(target);
        assert_eq!(show(&q.reply(&reply(&q, [1, 0], 1, &rec)).unwrap()).len(), 1);
    }
    // Pseudo-random garbage: no panic, no endless loop.
    let mut x = 1u32;
    for _ in 0..200_000 {
        let garbage: Vec<u8> = (0..40)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                // Mostly small values and pointers, to get past the checks.
                match x >> 28 {
                    0..8 => (x >> 8) as u8 % 6,
                    8..11 => 0xc0,
                    11..14 => (x >> 8) as u8 % 80,
                    _ => (x >> 8) as u8,
                }
            })
            .collect();
        show(&q.reply(&reply(&q, [1, 0], 9, &garbage)).unwrap());
    }
}

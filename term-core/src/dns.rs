//! DNS queries and replies for `nslookup` (RFC 1035): A and PTR records,
//! with the aliases on the way. (Everything else on the board resolves
//! names through the IP stack, which gives one address and no reasons.)

use core::fmt;
use core::net::Ipv4Addr;

use heapless::{String, Vec};

pub const PORT: u16 = 53;
/// Longest reply without EDNS.
pub const REPLY_MAX: usize = 512;
const NAME_MAX: usize = 255;
const HEADER: usize = 12;

const TYPE_A: u16 = 1;
const TYPE_CNAME: u16 = 5;
const TYPE_PTR: u16 = 12;
const CLASS_IN: u16 = 1;

/// Query packet; replies are checked against it.
pub struct Query(Vec<u8, { HEADER + NAME_MAX + 4 }>);

impl Query {
    /// The IPv4 addresses of `name`.
    pub fn address(id: u16, name: &str) -> Result<Self, &'static str> {
        Self::new(id, name, TYPE_A)
    }

    /// The name of `addr`.
    pub fn reverse(id: u16, addr: Ipv4Addr) -> Result<Self, &'static str> {
        use fmt::Write as _;
        let [a, b, c, d] = addr.octets();
        let mut name = String::<32>::new();
        let _ = write!(name, "{d}.{c}.{b}.{a}.in-addr.arpa");
        Self::new(id, &name, TYPE_PTR)
    }

    fn new(id: u16, name: &str, qtype: u16) -> Result<Self, &'static str> {
        const TOO_LONG: &str = "name too long";
        let name = name.strip_suffix('.').unwrap_or(name);
        // The packet form has one length byte more, and the final zero.
        if name.len() + 2 > NAME_MAX {
            return Err(TOO_LONG);
        }
        let mut p = Vec::new();
        let [id1, id2] = id.to_be_bytes();
        // Recursion desired, one question.
        let mut push = |b: &[u8]| p.extend_from_slice(b).map_err(|_| TOO_LONG);
        push(&[id1, id2, 0x01, 0, 0, 1, 0, 0, 0, 0, 0, 0])?;
        for label in name.split('.') {
            if label.is_empty() || label.len() > 63 || !label.bytes().all(|b| b.is_ascii_graphic()) {
                return Err("invalid name");
            }
            push(&[label.len() as u8])?;
            push(label.as_bytes())?;
        }
        push(&[0])?;
        push(&qtype.to_be_bytes())?;
        push(&CLASS_IN.to_be_bytes())?;
        Ok(Self(p))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// `msg` as the reply to this query; None if it is something else.
    pub fn reply<'a>(&self, msg: &'a [u8]) -> Option<Reply<'a>> {
        let question = &self.0[HEADER..];
        let is_reply = msg.get(2)? & 0x80 != 0;
        if !is_reply
            || msg[..2] != self.0[..2]
            || be16(msg, 4)? != 1
            || !msg.get(HEADER..self.0.len())?.eq_ignore_ascii_case(question)
        {
            return None;
        }
        Some(Reply { msg, answers: self.0.len() })
    }
}

pub struct Reply<'a> {
    msg: &'a [u8],
    /// Where the answer section starts.
    answers: usize,
}

impl<'a> Reply<'a> {
    /// The server's error, if it reports one.
    pub fn error(&self) -> Option<&'static str> {
        match self.msg[3] & 0x0F {
            0 => None,
            1 => Some("the server did not understand the query (FORMERR)"),
            2 => Some("the server failed (SERVFAIL)"),
            3 => Some("no such name (NXDOMAIN)"),
            5 => Some("the server refused to answer (REFUSED)"),
            _ => Some("the server reported an error"),
        }
    }

    /// Records were left out to fit the packet.
    pub fn truncated(&self) -> bool {
        self.msg[2] & 0x02 != 0
    }

    /// The A, CNAME and PTR records, up to the first malformed one.
    pub fn answers(&self) -> impl Iterator<Item = Record<'a>> + use<'a> {
        let msg = self.msg;
        let mut left = be16(msg, 6).unwrap_or(0);
        let mut pos = self.answers;
        core::iter::from_fn(move || {
            while left > 0 {
                left -= 1;
                let name = Name { msg, pos };
                let head = skip_name(msg, pos)?;
                let len = usize::from(be16(msg, head + 8)?);
                let start = head + 10;
                let data = msg.get(start..start + len)?;
                pos = start + len;
                if be16(msg, head + 2)? != CLASS_IN {
                    continue;
                }
                let data = match be16(msg, head)? {
                    TYPE_A => Data::Address(Ipv4Addr::from(<[u8; 4]>::try_from(data).ok()?)),
                    TYPE_CNAME => Data::Alias(Name { msg, pos: start }),
                    TYPE_PTR => Data::Name(Name { msg, pos: start }),
                    _ => continue,
                };
                return Some(Record { name, data });
            }
            None
        })
    }
}

pub struct Record<'a> {
    pub name: Name<'a>,
    pub data: Data<'a>,
}

pub enum Data<'a> {
    Address(Ipv4Addr),
    /// `Record::name` is another name for this one.
    Alias(Name<'a>),
    /// Name of the address asked for.
    Name(Name<'a>),
}

/// Name inside a reply, possibly compressed. `Display` shows at most 255
/// characters, with `?` for anything but printable ASCII.
pub struct Name<'a> {
    msg: &'a [u8],
    pos: usize,
}

impl fmt::Display for Name<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use fmt::Write as _;
        let mut pos = self.pos;
        // Pointers must lead further back each time, so this ends.
        let mut limit = self.pos;
        let mut shown = 0;
        while let Some(&len) = self.msg.get(pos) {
            match len {
                0 => break,
                1..=0x3F => {
                    let Some(label) = self.msg.get(pos + 1..pos + 1 + usize::from(len)) else { break };
                    if shown + 1 + label.len() > NAME_MAX {
                        break;
                    }
                    if shown > 0 {
                        f.write_char('.')?;
                    }
                    for &b in label {
                        f.write_char(if b.is_ascii_graphic() { b as char } else { '?' })?;
                    }
                    shown += 1 + label.len();
                    pos += 1 + label.len();
                }
                _ => match pointer(self.msg, pos) {
                    Some(to) if to < limit => (pos, limit) = (to, to),
                    _ => break,
                },
            }
        }
        if shown == 0 { f.write_char('.') } else { Ok(()) }
    }
}

fn be16(msg: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*msg.get(at)?, *msg.get(at + 1)?]))
}

/// Target of the compression pointer at `pos`.
fn pointer(msg: &[u8], pos: usize) -> Option<usize> {
    let v = be16(msg, pos)?;
    (v >= 0xC000).then_some(usize::from(v & 0x3FFF))
}

/// Position after the name at `pos`.
fn skip_name(msg: &[u8], mut pos: usize) -> Option<usize> {
    loop {
        match *msg.get(pos)? {
            0 => return Some(pos + 1),
            len @ 1..=0x3F => pos += 1 + usize::from(len),
            _ => return pointer(msg, pos).map(|_| pos + 2),
        }
    }
}

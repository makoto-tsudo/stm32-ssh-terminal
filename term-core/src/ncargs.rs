//! Command line of `nc`.

use crate::settings::HOST_MAX;

pub const USAGE: &str = "usage: nc [-u] [-C] <host> <port>\n       nc -z <host> <port>\n       nc -l [-u] [-C] <port>";

#[derive(Debug, PartialEq, Eq)]
pub enum Mode<'a> {
    Connect(&'a str),
    /// Only see whether the port is open (TCP).
    Check(&'a str),
    Listen,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Args<'a> {
    pub mode: Mode<'a>,
    pub port: u16,
    pub udp: bool,
    /// Typed lines end in CR LF instead of LF.
    pub crlf: bool,
}

/// Flags may be combined (`-lu`) and may follow the other arguments;
/// `nc -l -p 5000` is the same as `nc -l 5000`.
pub fn parse<'a>(args: impl Iterator<Item = &'a str>) -> Result<Args<'a>, &'static str> {
    let (mut udp, mut crlf, mut listen, mut check, mut p_flag) = (false, false, false, false, false);
    let mut words = [None; 2];
    let mut n = 0;
    for a in args {
        if let Some(flags) = a.strip_prefix('-') {
            if flags.is_empty() {
                return Err("unknown option");
            }
            for f in flags.chars() {
                match f {
                    'u' => udp = true,
                    'C' => crlf = true,
                    'l' => listen = true,
                    'z' => check = true,
                    'p' => p_flag = true,
                    _ => return Err("unknown option"),
                }
            }
        } else {
            *words.get_mut(n).ok_or("too many arguments")? = Some(a);
            n += 1;
        }
    }
    if p_flag && !listen {
        return Err("-p works only with -l");
    }
    if check && (listen || udp) {
        return Err("-z works only for a TCP connection");
    }
    let (host, port) = match (listen, words) {
        (true, [Some(p), None]) => (None, p),
        (true, [Some(_), Some(_)]) => return Err("-l takes only a port"),
        (false, [Some(h), Some(p)]) => (Some(h), p),
        _ => return Err("missing argument"),
    };
    let port = port.parse().ok().filter(|p| *p != 0).ok_or("bad port number (1-65535)")?;
    if host.is_some_and(|h| h.len() > HOST_MAX) {
        return Err("host name too long");
    }
    let mode = match host {
        None if (udp, port) == (false, 22) => return Err("port 22 is used by the SSH server"),
        None if (udp, port) == (true, 68) => return Err("port 68 is used by DHCP"),
        None => Mode::Listen,
        Some(h) if check => Mode::Check(h),
        Some(h) => Mode::Connect(h),
    };
    Ok(Args { mode, port, udp, crlf })
}

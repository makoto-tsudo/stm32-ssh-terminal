//! Command line of the `ssh` client: `ssh [-p port] [-l user] [user@]host [command...]`.

use heapless::String;

use crate::settings::HOST_MAX;

pub const CMD_MAX: usize = 128;
pub const DEFAULT_PORT: u16 = 22;
pub const USAGE: &str = "usage: ssh [-p port] [-l user] [user@]host [command...]";

/// Parsed command line.
#[derive(Debug, PartialEq, Eq)]
pub struct Target<'a> {
    pub user: &'a str,
    pub host: &'a str,
    pub port: u16,
    /// Remote command; empty for an interactive shell.
    pub command: String<CMD_MAX>,
}

pub fn parse<'a>(mut args: impl Iterator<Item = &'a str>, default_user: &'a str) -> Result<Target<'a>, &'static str> {
    let mut port = DEFAULT_PORT;
    let mut user: Option<&str> = None;
    let dest = loop {
        match args.next() {
            Some("-p") => {
                port = args.next().and_then(|p| p.parse().ok()).filter(|p| *p != 0).ok_or("-p needs a port number (1-65535)")?
            }
            Some("-l") => user = Some(args.next().ok_or("-l needs a user name")?),
            Some(a) if a.starts_with('-') => return Err("unknown option"),
            Some(a) => break a,
            None => return Err("missing destination"),
        }
    };
    // Split at the last '@', like OpenSSH: user names may contain '@'.
    let (user, host) = match dest.rsplit_once('@') {
        Some((u, h)) => (u, h),
        None => (user.unwrap_or(default_user), dest),
    };
    if host.is_empty() || host.len() > HOST_MAX || user.is_empty() {
        return Err("bad destination");
    }
    let mut command = String::new();
    for (i, a) in args.enumerate() {
        if (i > 0 && command.push(' ').is_err()) || command.push_str(a).is_err() {
            return Err("command too long");
        }
    }
    Ok(Target { user, host, port, command })
}

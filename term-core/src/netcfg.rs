//! Static IPv4 settings: type, parsing and validation (hardware independent).
//!
//! Syntax (shell `ip static ...`):
//!   ADDR/PREFIX [gw GATEWAY] [dns DNS[,DNS[,DNS]]]
//!   PREFIX may also be a dotted netmask: 192.168.1.50/255.255.255.0

use core::fmt;
use core::net::Ipv4Addr;

use heapless::Vec;

pub const MAX_DNS: usize = 3;

/// Longest hostname (embassy-net's DHCP option 12 buffer).
pub const HOSTNAME_MAX: usize = 32;

/// A single DNS label (RFC 1123): letters, digits and '-', 1..=32 chars,
/// not starting or ending with '-', not all digits.
pub fn validate_hostname(s: &str) -> Result<(), &'static str> {
    if s.is_empty() || s.len() > HOSTNAME_MAX {
        return Err("hostname must be 1..32 characters");
    }
    if !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err("hostname may contain only letters, digits and '-'");
    }
    if s.starts_with('-') || s.ends_with('-') {
        return Err("hostname must not start or end with '-'");
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        return Err("hostname must not be all digits");
    }
    Ok(())
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StaticIp {
    pub addr: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Option<Ipv4Addr>,
    pub dns: Vec<Ipv4Addr, MAX_DNS>,
}

impl StaticIp {
    fn mask(prefix: u8) -> u32 {
        if prefix == 0 { 0 } else { u32::MAX << (32 - u32::from(prefix)) }
    }

    fn same_subnet(&self, other: Ipv4Addr) -> bool {
        let m = Self::mask(self.prefix);
        u32::from(self.addr) & m == u32::from(other) & m
    }

    /// `a` is this subnet's network or broadcast address (/31 and /32
    /// have neither).
    fn is_subnet_edge(&self, a: Ipv4Addr) -> bool {
        if self.prefix > 30 {
            return false;
        }
        let host = u32::from(a) & !Self::mask(self.prefix);
        host == 0 || host == !Self::mask(self.prefix)
    }

    /// The broadcast address of this subnet, or 255.255.255.255.
    pub fn is_broadcast(&self, a: Ipv4Addr) -> bool {
        let host = !Self::mask(self.prefix);
        a.is_broadcast() || (self.prefix <= 30 && self.same_subnet(a) && u32::from(a) & host == host)
    }

    /// Can a packet to the single host `to` be sent with these settings?
    pub fn check_destination(&self, to: Ipv4Addr) -> Result<(), &'static str> {
        if !usable_host(to) {
            return Err("not a host address");
        }
        if to == self.addr {
            return Err("this is the board's own address");
        }
        if self.same_subnet(to) {
            if self.is_subnet_edge(to) {
                return Err("network or broadcast address");
            }
        } else if self.gateway.is_none() {
            return Err("no route (outside the subnet, and no gateway is set)");
        }
        Ok(())
    }
}

impl fmt::Display for StaticIp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)?;
        if let Some(g) = self.gateway {
            write!(f, " gw {}", g)?;
        }
        for (i, d) in self.dns.iter().enumerate() {
            write!(f, "{}{}", if i == 0 { " dns " } else { "," }, d)?;
        }
        Ok(())
    }
}

fn parse_addr(s: &str) -> Result<Ipv4Addr, &'static str> {
    s.parse().map_err(|_| "invalid IPv4 address")
}

fn parse_prefix(s: &str) -> Result<u8, &'static str> {
    if s.contains('.') {
        let m = u32::from(parse_addr(s).map_err(|_| "invalid netmask")?);
        let p = m.leading_ones();
        if m.checked_shl(p).unwrap_or(0) != 0 {
            return Err("netmask is not contiguous");
        }
        Ok(p as u8)
    } else {
        s.parse::<u8>().map_err(|_| "invalid prefix length")
    }
}

fn usable_host(a: Ipv4Addr) -> bool {
    !(a.is_unspecified() || a.is_broadcast() || a.is_multicast() || a.is_loopback())
}

pub fn parse<'a>(mut args: impl Iterator<Item = &'a str>) -> Result<StaticIp, &'static str> {
    let first = args.next().ok_or("missing ADDR/PREFIX")?;
    let (a, p) = first.split_once('/').ok_or("prefix required, e.g. 192.168.1.50/24")?;
    let addr = parse_addr(a)?;
    let prefix = parse_prefix(p)?;
    if !(1..=32).contains(&prefix) {
        return Err("prefix must be 1..32");
    }
    let mut ip = StaticIp { addr, prefix, gateway: None, dns: Vec::new() };
    if !usable_host(addr) {
        return Err("address is not a usable host address");
    }
    if ip.is_subnet_edge(addr) {
        return Err("address is the network or broadcast address");
    }
    while let Some(kw) = args.next() {
        let val = args.next().ok_or("missing value after gw/dns")?;
        match kw {
            "gw" | "gateway" => {
                let g = parse_addr(val)?;
                if !usable_host(g) || g == addr {
                    return Err("invalid gateway");
                }
                if !ip.same_subnet(g) {
                    return Err("gateway is not in the subnet");
                }
                if ip.is_subnet_edge(g) {
                    return Err("gateway is the network or broadcast address");
                }
                ip.gateway = Some(g);
            }
            "dns" => {
                for d in val.split(',').filter(|d| !d.is_empty()) {
                    let d = parse_addr(d)?;
                    if !usable_host(d) {
                        return Err("invalid DNS server");
                    }
                    ip.dns.push(d).map_err(|_| "at most 3 DNS servers")?;
                }
            }
            _ => return Err("expected 'gw' or 'dns'"),
        }
    }
    Ok(ip)
}

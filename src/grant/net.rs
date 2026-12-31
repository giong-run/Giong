//! Hosts, addresses and ranges: what a rule for a connect or a listener names,
//! and which addresses neither a range nor a name gives by itself.
//!
//! The lists here are part of what grants promise: see *Names and addresses*
//! in the [module documentation](super).

use std::borrow::Cow;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use super::text::shown;

/// Why a rule is not taken, and what to write in its place.
#[derive(Clone, Debug)]
pub(crate) struct Wrong {
    pub(crate) why: Cow<'static, str>,
    pub(crate) fix: Cow<'static, str>,
}

pub(crate) fn wrong<T>(
    why: impl Into<Cow<'static, str>>,
    fix: impl Into<Cow<'static, str>>,
) -> Result<T, Wrong> {
    let (why, fix) = (why.into(), fix.into());
    Err(Wrong { why, fix })
}

const fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(a, b, c, d))
}

const fn v6(a: u16, b: u16, c: u16, f: u16, g: u16, h: u16) -> IpAddr {
    IpAddr::V6(Ipv6Addr::new(a, b, c, 0, 0, f, g, h))
}

type Block = (IpAddr, u8);

/// The blocks no range may touch, with what they are. These stay as they are:
/// one more would refuse a range that a release has taken.
const BLOCKS: [(Block, &str); 9] = [
    ((v4(0, 0, 0, 0), 8), "0.0.0.0/8, this machine"),
    ((v4(127, 0, 0, 0), 8), "loopback addresses (127.0.0.0/8)"),
    (
        (v4(169, 254, 0, 0), 16),
        "link-local addresses (169.254.0.0/16)",
    ),
    // For protocols of the IETF (RFC 6890), and no host's: a cloud has its
    // metadata service there, see `METADATA`.
    ((v4(192, 0, 0, 0), 24), "reserved addresses (192.0.0.0/24)"),
    ((v4(224, 0, 0, 0), 4), "multicast addresses (224.0.0.0/4)"),
    ((v4(240, 0, 0, 0), 4), "reserved addresses (240.0.0.0/4)"),
    (
        (v6(0, 0, 0, 0, 0, 0), 96),
        "the loopback address and other forms of IPv4 addresses (::/96)",
    ),
    (
        (v6(0xfe80, 0, 0, 0, 0, 0), 10),
        "link-local addresses (fe80::/10)",
    ),
    (
        (v6(0xff00, 0, 0, 0, 0, 0), 8),
        "multicast addresses (ff00::/8)",
    ),
];

/// Metadata and credential services of clouds at addresses that are not
/// link-local, most of them inside ranges that people grant: a range around one
/// does not give it. These are the ones known here, not all there are, and the
/// list may grow in any release.
pub(crate) const METADATA: [IpAddr; 9] = [
    // Alibaba Cloud ECS instance metadata, with the credentials of a role.
    // https://www.alibabacloud.com/help/en/ecs/user-guide/view-instance-metadata/
    v4(100, 100, 100, 200),
    // Azure's address of the host for its virtual machines (WireServer).
    // https://learn.microsoft.com/en-us/azure/virtual-network/what-is-ip-address-168-63-129-16
    v4(168, 63, 129, 16),
    // Oracle Compute Classic instance metadata, in one of the `BLOCKS`.
    // https://docs.oracle.com/en/cloud/iaas/compute-iaas-cloud/stcsg/retrieving-instance-metadata.html
    v4(192, 0, 0, 192),
    // Amazon EC2 instance metadata over IPv6.
    // https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/instancedata-data-retrieval.html
    v6(0xfd00, 0xec2, 0, 0, 0, 0x254),
    // Amazon EKS Pod Identity Agent, which hands out a pod's credentials.
    // https://docs.aws.amazon.com/eks/latest/userguide/pod-id-agent-setup.html
    v6(0xfd00, 0xec2, 0, 0, 0, 0x23),
    // Google Compute Engine metadata over IPv6.
    // https://docs.cloud.google.com/compute/docs/metadata/querying-metadata
    v6(0xfd20, 0xce, 0, 0, 0, 0x254),
    // Oracle Cloud instance metadata, for instances with IPv6 alone.
    // https://docs.oracle.com/en-us/iaas/Content/Compute/Tasks/gettingmetadata.htm
    v6(0xfd00, 0xc1, 0, 0, 0xa9fe, 0xa9fe),
    // Scaleway instance metadata over IPv6.
    // https://docs.cloud-init.io/en/latest/reference/datasources/scaleway.html
    v6(0xfd00, 0x42, 0, 0, 0, 0x42),
    // Akamai Cloud (Linode) instance metadata over IPv6.
    // https://docs.cloud-init.io/en/latest/reference/datasources/akamai.html
    v6(0xfd00, 0xa9fe, 0xa9fe, 0, 0, 1),
];

/// The private networks, where a name leads only if its rule says so. This
/// list may grow in any release.
const PRIVATE: [Block; 6] = [
    (v4(10, 0, 0, 0), 8),
    (v4(172, 16, 0, 0), 12),
    (v4(192, 168, 0, 0), 16),
    (v4(100, 64, 0, 0), 10),
    (v6(0xfc00, 0, 0, 0, 0, 0), 7),
    // Site-local, which RFC 3879 took out of use, and which networks set up
    // before it may still have.
    (v6(0xfec0, 0, 0, 0, 0, 0), 10),
];

/// Where every address stands for an IPv4 one (see [`carried`]): no range
/// lies in them, and none around them gives them. This list may grow in any
/// release.
pub(crate) const CARRIERS: [Block; 5] = [
    (v6(0, 0, 0, 0xffff, 0, 0), 96),
    (IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0xffff, 0, 0, 0)), 96),
    (v6(0x64, 0xff9b, 0, 0, 0, 0), 96),
    (v6(0x64, 0xff9b, 1, 0, 0, 0), 48),
    (v6(0x2002, 0, 0, 0, 0, 0), 16),
];

/// The length of a prefix that is one address.
pub(crate) fn full(ip: IpAddr) -> u8 {
    if ip.is_ipv4() {
        32
    } else {
        128
    }
}

/// The address as a number, at the top of 128 bits.
fn bits(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(a) => u128::from(u32::from(a)) << 96,
        IpAddr::V6(a) => a.into(),
    }
}

/// The mask of a prefix of `len` bits, for [`bits`].
fn mask(len: u8) -> u128 {
    u128::MAX.checked_shl(128 - u32::from(len)).unwrap_or(0)
}

/// Every address of the range `inner` is one of `net`. An IPv4 address is in
/// no IPv6 range.
#[inline]
pub(crate) fn covers(net: Block, inner: Block) -> bool {
    net.0.is_ipv4() == inner.0.is_ipv4()
        && net.1 <= inner.1
        && (bits(net.0) ^ bits(inner.0)) & mask(net.1) == 0
}

fn in_block(net: Block, ip: IpAddr) -> bool {
    covers(net, (ip, full(ip)))
}

/// An IPv4-mapped IPv6 address as the IPv4 address, which it is.
#[inline]
pub(crate) fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

/// The IPv4 host that packets to `ip` are for, if it is an IPv6 address
/// written as one:
///
/// - `::ffff:a.b.c.d` (IPv4-mapped), which is that address;
/// - `64:ff9b::a.b.c.d`, which a NAT64 gateway translates to it (RFC 6052),
///   and `64:ff9b:1::/48` by its last 32 bits, for gateways of a network's
///   own (RFC 8215);
/// - `2002:aabb:ccdd::/48` (6to4, RFC 3056), sent to it in a tunnel;
/// - `::ffff:0:a.b.c.d` (IPv4-translated, RFC 2765), which translators of
///   before RFC 6145 send on to it.
///
/// (`::a.b.c.d`, IPv4-compatible, is special as a whole: Linux with the
/// `sit0` tunnel device up gives itself such an address for each IPv4 address
/// it has, `127.0.0.1` too. What cannot be seen here is an address for a NAT64
/// gateway whose prefix is one of the network it is in, or one of its own
/// shorter than 96 bits, with the IPv4 address further to the front.)
fn carried(ip: IpAddr) -> Option<IpAddr> {
    let IpAddr::V6(ip) = ip else { return None };
    let v4 = |a: u16, b: u16| Some(Ipv4Addr::from(u32::from(a) << 16 | u32::from(b)).into());
    match ip.segments() {
        [0, 0, 0, 0, 0, 0xffff, a, b]
        | [0, 0, 0, 0, 0xffff, 0, a, b]
        | [0x64, 0xff9b, 0, 0, 0, 0, a, b]
        | [0x64, 0xff9b, 1, _, _, _, a, b]
        | [0x2002, a, b, ..] => v4(a, b),
        _ => None,
    }
}

/// Loopback, link-local, multicast and reserved addresses, and [`METADATA`]:
/// reached by a rule that names that one address, or loopback by the host
/// `localhost`, and in no other way.
pub(crate) fn is_special(ip: IpAddr) -> bool {
    METADATA.contains(&ip)
        || BLOCKS.iter().any(|&(block, _)| in_block(block, ip))
        || carried(ip).is_some_and(is_special)
}

/// An address of a private network.
pub(crate) fn is_private(ip: IpAddr) -> bool {
    PRIVATE.iter().any(|&net| in_block(net, ip)) || carried(ip).is_some_and(is_private)
}

/// Neither special nor private: where every granted name may lead.
#[inline]
pub(crate) fn is_ordinary(ip: IpAddr) -> bool {
    !is_special(ip) && !is_private(ip)
}

/// An address that a range around it does not give.
pub(crate) fn out_of_ranges(ip: IpAddr) -> bool {
    is_special(ip) || carried(ip).is_some()
}

pub(crate) fn is_loopback(ip: IpAddr) -> bool {
    canonical(ip).is_loopback()
}

/// Link-local, or a metadata service: no message offers a rule for it. Asking
/// for one is how a forged request gets at the credentials of a machine, and
/// whoever reads the message may paste what it says.
pub(crate) fn is_not_offered(ip: IpAddr) -> bool {
    let link_local = match ip {
        IpAddr::V4(a) => a.is_link_local(),
        // fe80::/10
        IpAddr::V6(a) => (a.segments()[0] & 0xffc0) == 0xfe80,
    };
    link_local || METADATA.contains(&ip) || carried(ip).is_some_and(is_not_offered)
}

/// What `ip` is, for a refusal: of one that is not ordinary.
pub(crate) fn kind_of(ip: IpAddr) -> String {
    if let (Some(inner), false) = (carried(ip), canonical(ip).is_ipv4()) {
        return format!("which stands for {inner}, {}", kind_of(inner));
    }
    let ip = canonical(ip);
    let kind = if ip.is_loopback() {
        "a loopback address"
    } else if ip.is_unspecified() {
        "which is this machine"
    } else if METADATA.contains(&ip) || ip == v4(169, 254, 169, 254) {
        "the metadata service of a cloud"
    } else if is_not_offered(ip) {
        "a link-local address"
    } else if ip.is_multicast() {
        "a multicast address"
    } else if is_special(ip) {
        "a reserved address"
    } else {
        "an address of a private network"
    };
    kind.to_owned()
}

/// Whom a rule for connecting names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Host {
    /// A host name, lower case, without a dot at its end.
    Name(String),
    /// `.example.com` for `*.example.com`.
    Beneath(String),
    /// An address, for a prefix that is all of it, or a range.
    Net(IpAddr, u8),
}

/// The method that a target was given to, for what an error says to write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Method {
    Connect,
    ConnectPrivate,
    Listen,
    /// Where a secret may go, which is no rule of the text form.
    Secret,
}

/// What a target is read for.
#[derive(Clone, Copy)]
struct For {
    method: Method,
    /// Whether an error says what to write in its place. Not while such a rule
    /// is tried itself, so that no error leads to the next.
    offers: bool,
}

impl For {
    /// The rule that gives `target` to this method, for a message.
    fn rule(self, target: &str) -> String {
        match self.method {
            Method::Connect => format!("`connect {target}`"),
            Method::ConnectPrivate => format!("`connect_private {target}`"),
            Method::Listen => format!("`listen {target}`"),
            Method::Secret => format!("`{target}`"),
        }
    }

    /// The method for an address: a name's own does not take one.
    fn of_address(mut self) -> Self {
        if self.method == Method::ConnectPrivate {
            self.method = Method::Connect;
        }
        self
    }

    /// [`rule`](Self::rule), if it is one that builds and that a message may
    /// offer.
    fn offer(self, target: &str) -> Option<String> {
        if !self.offers {
            return None;
        }
        let tried = For {
            offers: false,
            ..self
        };
        let ip = match self.method {
            Method::Listen => Some(read_listen(tried, target).ok()?.0),
            _ => match read_connect(tried, target).ok()?.0 {
                Host::Net(ip, len) if len == full(ip) => Some(ip),
                _ => None,
            },
        };
        let offered = !ip.is_some_and(is_not_offered);
        offered.then(|| self.rule(target))
    }

    /// `offer` of the first of `targets` that has one.
    fn first(self, targets: &[String]) -> Option<String> {
        targets.iter().find_map(|t| self.offer(t))
    }
}

/// The two ways to write a host and a port, for a message.
fn as_written(ip: IpAddr, prefix: Option<u8>) -> String {
    let prefix = prefix.map_or(String::new(), |n| format!("/{n}"));
    match ip {
        IpAddr::V4(ip) => format!("{ip}{prefix}"),
        IpAddr::V6(ip) => format!("[{ip}{prefix}]"),
    }
}

/// `host` and `port` as [`connect`] and [`listen`] read them.
pub(crate) fn written(host: &Host, port: Option<u16>) -> String {
    let host = match host {
        Host::Name(name) => name.clone(),
        Host::Beneath(suffix) => format!("*{suffix}"),
        Host::Net(ip, len) => as_written(*ip, (*len != full(*ip)).then_some(*len)),
    };
    match port {
        Some(port) => format!("{host}:{port}"),
        None => format!("{host}:*"),
    }
}

/// The host, the port as it is written, and whether the host was in brackets.
fn split(m: For, t: &str) -> Result<(&str, &str, bool), Wrong> {
    const PORT: &str = "it has no port";
    let any = |host: &str| match m.method {
        Method::Listen => String::new(),
        _ => {
            let with = |m: For| m.offer(&format!("{host}:*"));
            let any = with(m).or_else(|| with(m.of_address()));
            any.map_or(String::new(), |any| format!(", or {any} for any port"))
        }
    };
    let example = match m.method {
        Method::Listen => "127.0.0.1:8080",
        _ => "api.example.com:443",
    };
    let no_port = |host: &str| {
        let port = example.rsplit(':').next().unwrap_or_default();
        let with = |m: For| m.offer(&format!("{host}:{port}"));
        match with(m).or_else(|| with(m.of_address())) {
            Some(rule) => wrong(PORT, format!("write {rule}{}", any(host))),
            None => wrong(PORT, format!("write {}", m.rule(example))),
        }
    };
    if let Some(rest) = t.strip_prefix('[') {
        return match rest.split_once("]:") {
            Some((host, port)) => Ok((host, port, true)),
            None if rest.ends_with(']') => no_port(t),
            None => wrong(
                "a bracket is not closed",
                format!(
                    "write an IPv6 address as in {}",
                    m.of_address().rule("[2001:db8::1]:443")
                ),
            ),
        };
    }
    match t.rsplit_once(':') {
        None => no_port(t),
        Some((host, _)) if host.contains(':') => {
            let (last, port) = (host, &t[host.len() + 1..]);
            let whole = [
                format!("[{last}]:{port}"),
                format!("[{t}]:443"),
                "[2001:db8::1]:443".to_owned(),
            ];
            let rule = m.of_address().first(&whole);
            wrong(
                "an IPv6 address needs brackets, to tell it from the port",
                format!("write {}", rule.unwrap_or_default()),
            )
        }
        Some((host, port)) => Ok((host, port, false)),
    }
}

/// A port from `least` on, without a sign or a zero before it.
fn number(port: &str, least: u16) -> Option<u16> {
    let digits = !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    let n = port.parse::<u16>().ok().filter(|_| digits)?;
    (n >= least && (port == "0" || !port.starts_with('0'))).then_some(n)
}

fn no_port(port: &str) -> String {
    match port {
        "" => "it has no port".to_owned(),
        port => format!("`{}` is no port", shown(port)),
    }
}

/// The port that `port`, which is none, was meant to be, if it is a number.
fn tidied(port: &str) -> Option<u16> {
    number(port.trim_start_matches(['+', '0']), 1)
}

/// `t` is a URL: the host and the port in it.
fn url(m: For, scheme: &str, rest: &str) -> Wrong {
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let at = authority.rsplit('@').next().unwrap_or("");
    let port = match scheme {
        "http" | "ws" => 80,
        _ => 443,
    };
    let example = "api.example.com:443".to_owned();
    let rule = m.first(&[at.to_owned(), format!("{at}:{port}"), example]);
    Wrong {
        why: "it is a URL".into(),
        fix: format!("write the host and the port: {}", rule.unwrap_or_default()).into(),
    }
}

/// Reads what a rule for connecting names: `host:port`, `*.example.com:port`,
/// `10.0.0.7:port`, `10.0.0.0/8:port`, `[fd00::/8]:port`, and `*` for any
/// port. What it does not know is an error.
pub(crate) fn connect(method: Method, t: &str) -> Result<(Host, Option<u16>), Wrong> {
    let offers = true;
    read_connect(For { method, offers }, t)
}

fn read_connect(m: For, t: &str) -> Result<(Host, Option<u16>), Wrong> {
    if let Some((scheme, rest)) = t.split_once("://") {
        return Err(url(m, scheme, rest));
    }
    let (host, port, bracketed) = split(m, t)?;
    let port = match (port, number(port, 1)) {
        ("*", _) => None,
        (_, Some(port)) => Some(port),
        _ => {
            let host = &t[..t.len() - port.len() - 1];
            // Any port at all shows how one is written.
            let port = tidied(port).unwrap_or(443);
            let rule = m.offer(&format!("{host}:{port}"));
            return wrong(
                no_port(&t[host.len() + 1..]),
                format!(
                    "write a number from 1 to 65535, without a sign or a zero before it, or `*` \
                     for any port{}",
                    rule.map_or(String::new(), |rule| format!(": {rule}"))
                ),
            );
        }
    };
    let (addr, prefix) = match host.split_once('/') {
        Some((addr, prefix)) => (addr, Some(prefix)),
        None => (host, None),
    };
    // Names have no `%`: this is an address with an interface.
    if let (true, Some((ip, _))) = (bracketed, addr.split_once('%')) {
        let rule = m.of_address().offer(&format!("[{ip}]:{}", of(port)));
        return wrong(
            "an interface (`%`) is no part of a rule, which is for the address on any",
            match rule {
                Some(rule) => format!("write {rule}"),
                None => "write the address without it".to_owned(),
            },
        );
    }
    match addr.parse::<IpAddr>() {
        Ok(ip) => net(m, ip, prefix, port, bracketed),
        Err(_) if bracketed => {
            let plain = format!("{host}:{}", of(port));
            let rule = m.offer(&plain);
            let rule = rule.unwrap_or_else(|| m.of_address().rule("[2001:db8::1]:443"));
            wrong("brackets are for an IPv6 address", format!("write {rule}"))
        }
        Err(_) => name(m, host, port).map(|host| (host, port)),
    }
}

fn of(port: Option<u16>) -> String {
    port.map_or("*".to_owned(), |port| port.to_string())
}

/// [`connect`] for an address or a range.
fn net(
    m: For,
    ip: IpAddr,
    prefix: Option<&str>,
    port: Option<u16>,
    bracketed: bool,
) -> Result<(Host, Option<u16>), Wrong> {
    let own = m.method;
    let m = m.of_address();
    let offer = |ip: IpAddr, prefix: Option<u8>| {
        m.offer(&format!("{}:{}", as_written(ip, prefix), of(port)))
    };
    let len = match prefix.map(|n| (n, n.parse::<u8>())) {
        None => full(ip),
        Some((n, Ok(len))) if len <= full(ip) && len.to_string() == n => len,
        Some((n, parsed)) => {
            let len = parsed.ok().filter(|len| *len <= full(ip));
            let rule = len.and_then(|len| offer(ip, Some(len)));
            let example = match ip {
                IpAddr::V4(_) => "10.0.0.0/8:443",
                IpAddr::V6(_) => "[fd00::/8]:443",
            };
            return wrong(
                format!(
                    "`/{}` is no prefix of an IPv{} address",
                    shown(n),
                    if ip.is_ipv4() { 4 } else { 6 }
                ),
                format!(
                    "write a number from 0 to {} after the slash, as in {}",
                    full(ip),
                    rule.unwrap_or_else(|| m.rule(example))
                ),
            );
        }
    };
    if ip.is_ipv4() && bracketed {
        let rule = offer(ip, prefix.map(|_| len));
        return wrong(
            "brackets are for an IPv6 address",
            match rule {
                Some(rule) => format!("write {rule}"),
                None => "write an IPv4 address without them".to_owned(),
            },
        );
    }
    if let (IpAddr::V4(inner), 96..) = (canonical(ip), if ip.is_ipv6() { len } else { 0 }) {
        let rule = offer(inner.into(), (len < 128).then(|| len - 96));
        return wrong(
            "it is an IPv4 address in the form of an IPv6 one",
            match rule {
                Some(rule) => format!("write {rule}"),
                None => "write the IPv4 address or range".to_owned(),
            },
        );
    }
    if own == Method::ConnectPrivate {
        let rule = offer(ip, (len < full(ip)).then_some(len));
        return wrong(
            "an address is not looked up",
            match rule {
                Some(rule) => format!("write {rule}"),
                None => "write the name of the host, or grant the address with `connect`".into(),
            },
        );
    }
    if len == full(ip) {
        if ip.is_unspecified() {
            let this = match ip {
                IpAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
                IpAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
            };
            return wrong(
                format!("{ip} is the address of no host"),
                format!(
                    "for this machine write {}",
                    offer(this, None).unwrap_or_default()
                ),
            );
        }
        return Ok((Host::Net(ip, len), port));
    }
    let first = match ip {
        IpAddr::V4(_) => Ipv4Addr::from(((bits(ip) & mask(len)) >> 96) as u32).into(),
        IpAddr::V6(_) => IpAddr::V6((bits(ip) & mask(len)).into()),
    };
    if first != ip {
        let one = offer(ip, None).map(|rule| format!("write {rule} for the address"));
        let range = offer(first, Some(len)).map(|rule| format!("{rule} for the range"));
        let fix = match (one, range) {
            (Some(one), Some(range)) => format!("{one}, or {range}"),
            (Some(one), None) => one,
            (None, Some(range)) => format!("write {range}"),
            (None, None) => "write the address alone, without a prefix".to_owned(),
        };
        return wrong(format!("{ip}/{len} says one address and a range"), fix);
    }
    if len == 0 {
        return wrong(
            "there is no rule for every address",
            format!(
                "name the hosts ({}), or the ranges they are in ({})",
                m.rule("api.example.com:443"),
                m.rule("10.0.0.0/8:443")
            ),
        );
    }
    let range = (ip, len);
    let touched = |block: Block| covers(range, block) || covers(block, range);
    if let Some((block, what)) = BLOCKS.iter().find(|(block, _)| touched(*block)) {
        // What one of these ranges is written for is mostly loopback.
        let one = match block.0 {
            IpAddr::V4(a) if a.is_loopback() => offer(Ipv4Addr::LOCALHOST.into(), None),
            IpAddr::V6(a) if a.is_unspecified() => offer(Ipv6Addr::LOCALHOST.into(), None),
            _ => None,
        };
        return wrong(
            format!(
                "{} {what}, which no range gives",
                match covers(*block, range) {
                    true => "it lies in",
                    false => "it reaches into",
                }
            ),
            match one {
                Some(one) => format!("name the one address: {one}"),
                None => format!(
                    "name the hosts ({}), or narrower ranges ({})",
                    m.rule("api.example.com:443"),
                    m.rule("10.0.0.0/8:443")
                ),
            },
        );
    }
    if CARRIERS.iter().any(|&block| covers(block, range)) {
        return wrong(
            "its addresses stand for IPv4 ones, and no range gives those",
            format!(
                "name the host ({}), or the one address",
                m.rule("api.example.com:443")
            ),
        );
    }
    Ok((Host::Net(ip, len), port))
}

/// [`connect`] for a host name.
fn name(m: For, host: &str, port: Option<u16>) -> Result<Host, Wrong> {
    let example = |host: &str| m.rule(&format!("{host}:{}", of(port)));
    let lower = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    if lower.is_empty() {
        return wrong(
            "it names no host",
            format!("write {}", example("api.example.com")),
        );
    }
    if lower == "*" {
        return wrong(
            "there is no rule for every host",
            format!(
                "name the hosts, or write {} for all of a domain",
                example("*.example.com")
            ),
        );
    }
    let (wild, base) = match lower.strip_prefix("*.") {
        Some(base) => (true, base),
        None => (false, &*lower),
    };
    if base.contains('*') {
        return wrong(
            "`*` stands for whole names at the start alone",
            format!(
                "write {} for every name beneath example.com",
                example("*.example.com")
            ),
        );
    }
    if !base.is_ascii() {
        return wrong(
            "the name is not ASCII",
            "write its `xn--` form, which is what is looked up",
        );
    }
    let label = |l: &str| {
        let part = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
        !l.is_empty() && l.len() <= 63 && l.bytes().all(part)
    };
    if base.len() > 253 || !base.split('.').all(label) {
        return wrong(
            format!("`{}` is no host name", shown(host)),
            format!(
                "write letters, digits, `-` and `_` with single dots between them, as in {}",
                example("api.example.com")
            ),
        );
    }
    // Resolvers read `127.1`, `2130706433` and `0x7f.1` as addresses.
    let last = base.rsplit('.').next().unwrap_or(base);
    let hex = |l: &str| l.bytes().all(|b| b.is_ascii_hexdigit());
    if last.bytes().all(|b| b.is_ascii_digit()) || last.strip_prefix("0x").is_some_and(hex) {
        return wrong(
            "its last part is a number, which some resolvers read as an address",
            format!(
                "write an address as four numbers from 0 to 255, as in {}",
                m.of_address().rule(&format!("10.0.0.7:{}", of(port)))
            ),
        );
    }
    Ok(match wild {
        true => Host::Beneath(format!(".{base}")),
        false => Host::Name(lower),
    })
}

/// Reads what a rule for listening names: one address, and a port or 0 for
/// any free one.
pub(crate) fn listen(t: &str) -> Result<(IpAddr, u16), Wrong> {
    let (method, offers) = (Method::Listen, true);
    read_listen(For { method, offers }, t)
}

fn read_listen(m: For, t: &str) -> Result<(IpAddr, u16), Wrong> {
    if t.contains("://") {
        let fix = "write the address and the port: `listen 127.0.0.1:8080`";
        return wrong("it is a URL", fix);
    }
    let (host, port, bracketed) = match t.strip_prefix(':').unwrap_or(t) {
        port if number(port, 0).is_some() => ("", port, false),
        _ => split(m, t)?,
    };
    if port == "*" {
        let rule = m.offer(&format!("{}:0", &t[..t.len() - 2]));
        return wrong(
            "`*` is no port to listen on",
            format!(
                "write the port, or 0 for any free one: {}",
                rule.unwrap_or_else(|| m.rule("127.0.0.1:0"))
            ),
        );
    }
    let Some(number) = number(port, 0) else {
        let host = &t[..t.len() - port.len() - 1];
        let plain = tidied(port).unwrap_or(8080);
        let rules = [format!("{host}:{plain}"), "127.0.0.1:8080".to_owned()];
        return wrong(
            no_port(port),
            format!(
                "write a number from 1 to 65535 without a sign or a zero before it, or 0 for any \
                 free one: {}",
                m.first(&rules).unwrap_or_default()
            ),
        );
    };
    if host.is_empty() || host == "*" {
        return wrong(
            "it has no address",
            format!(
                "write {} for this machine alone, {} for every IPv4 address of it, or {} for \
                 every IPv6 one",
                m.rule(&format!("127.0.0.1:{number}")),
                m.rule(&format!("0.0.0.0:{number}")),
                m.rule(&format!("[::]:{number}"))
            ),
        );
    }
    let bare = host.split(['/', '%']).next().unwrap_or(host);
    let Ok(ip) = bare.parse::<IpAddr>() else {
        return wrong(
            "a rule for listening names an address and no host",
            format!("write {}", m.rule(&format!("127.0.0.1:{number}"))),
        );
    };
    let one = m.offer(&format!("{}:{number}", as_written(canonical(ip), None)));
    let write = |one: Option<String>| match one {
        Some(one) => format!("write {one}"),
        None => "write the one address".to_owned(),
    };
    if bare != host {
        let why = "it is a range, or names an interface, and a socket is bound to one address";
        return wrong(why, write(one));
    }
    if ip.is_ipv4() && bracketed {
        return wrong("brackets are for an IPv6 address", write(one));
    }
    if ip.is_ipv6() && canonical(ip).is_ipv4() {
        let why = "it is an IPv4 address in the form of an IPv6 one";
        return wrong(why, write(one));
    }
    Ok((ip, number))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn read(t: &str) -> Result<(Host, Option<u16>), Wrong> {
        connect(Method::Connect, t)
    }

    /// The last address of a block.
    fn last(net: Block) -> IpAddr {
        let last = bits(net.0) | !mask(net.1);
        match net.0 {
            IpAddr::V4(_) => Ipv4Addr::from((last >> 96) as u32).into(),
            IpAddr::V6(_) => Ipv6Addr::from(last).into(),
        }
    }

    #[test]
    fn what_a_rule_for_connecting_names() {
        let name = |s: &str| Host::Name(s.to_owned());
        let beneath = |s: &str| Host::Beneath(s.to_owned());
        let net = |s: &str, n: u8| Host::Net(ip(s), n);
        for (t, host, port, again) in [
            ("api.example.com:443", name("api.example.com"), 443, ""),
            (
                "API.Example.com.:443",
                name("api.example.com"),
                443,
                "api.example.com:443",
            ),
            ("localhost:1", name("localhost"), 1, ""),
            (
                "_dmarc.example.com:65535",
                name("_dmarc.example.com"),
                65535,
                "",
            ),
            ("10.example.com:80", name("10.example.com"), 80, ""),
            ("0x.example:80", name("0x.example"), 80, ""),
            ("*.example.com:*", beneath(".example.com"), 0, ""),
            ("*.internal:80", beneath(".internal"), 80, ""),
            (
                "*.Example.com.:80",
                beneath(".example.com"),
                80,
                "*.example.com:80",
            ),
            ("10.0.0.7:5432", net("10.0.0.7", 32), 5432, ""),
            ("10.0.0.7/32:1", net("10.0.0.7", 32), 1, "10.0.0.7:1"),
            ("127.0.0.1:*", net("127.0.0.1", 32), 0, ""),
            ("169.254.169.254:80", net("169.254.169.254", 32), 80, ""),
            ("[::1]:443", net("::1", 128), 443, ""),
            (
                "[2001:DB8::1]:443",
                net("2001:db8::1", 128),
                443,
                "[2001:db8::1]:443",
            ),
            (
                "[64:ff9b::a00:7]:5432",
                net("64:ff9b::a00:7", 128),
                5432,
                "",
            ),
            ("10.0.0.0/8:5432", net("10.0.0.0", 8), 5432, ""),
            ("8.0.0.0/7:53", net("8.0.0.0", 7), 53, ""),
            ("100.64.0.0/10:*", net("100.64.0.0", 10), 0, ""),
            ("[fd00::/8]:443", net("fd00::", 8), 443, ""),
            ("[2000::/3]:443", net("2000::", 3), 443, ""),
        ] {
            let port = Some(port).filter(|p| *p != 0);
            assert_eq!(read(t).unwrap(), (host.clone(), port), "{t}");
            // As it is written again, it is read as the same.
            let again = if again.is_empty() { t } else { again };
            assert_eq!(written(&host, port), again);
            assert_eq!(read(again).unwrap(), (host, port), "{again}");
        }
        for t in ["db.internal:5432", "*.internal:*", "localhost:80"] {
            assert_eq!(
                connect(Method::ConnectPrivate, t).unwrap(),
                read(t).unwrap()
            );
        }
    }

    #[test]
    fn what_names_nothing_is_an_error() {
        let long = format!("{}.example:1", "a".repeat(64));
        let longer = format!("{}example:1", "a.".repeat(124));
        for t in [
            "",
            ":",
            ":443",
            "a",
            "a:",
            "a:0",
            "a:00",
            "a:+443",
            "a:-1",
            "a:0443",
            "a:65536",
            "a:443 ",
            " a:443",
            "a: 443",
            "a:4\u{664}3",
            "a b:1",
            "a\tb:1",
            "a\0:1",
            "a#b:1",
            "*",
            "*:443",
            "*:*",
            "*.:1",
            "*.*.example:1",
            "a.*.example:1",
            "foo*.example:1",
            "*example.com:1",
            "a..example:1",
            ".example:1",
            "a.example..:1",
            "-",
            "a/b:1",
            "a.example/24:1",
            "user@a.example:1",
            "vi\u{1ec7}t.example:1",
            &long,
            &longer,
            // What some resolver reads as an address.
            "127.1:80",
            "2130706433:80",
            "0x7f000001:80",
            "0x7f.1:80",
            "0177.0.0.1:80",
            "1.2.3.4.5:80",
            "10.0.0.7.:80",
            "127.0.0.0x1:80",
            "0x:80",
            "a.0x7F:80",
            "https://a.example/x",
            "http://a.example",
            "://",
            "a://b:1",
            "::1",
            "::1:443",
            "fd00::/8:443",
            "[::1]",
            "[::1",
            "[::1]443",
            "[]:1",
            "[a.example]:80",
            "[10.0.0.1]:80",
            "[10.0.0.0/8]:80",
            "[fe80::1%eth0]:1",
            "[fe80::1%25eth0]:1",
            "[[::1]]:1",
            "10.0.0.0/33:1",
            "10.0.0.0/08:1",
            "10.0.0.0/+8:1",
            "10.0.0.0/:1",
            "10.0.0.0/8/8:1",
            "10.0.0.0/-1:1",
            "10.0.0.0/256:1",
            "[fd00::/129]:1",
            "10.0.0.7/8:1",
            "[fd00::1/8]:1",
            "0.0.0.0:80",
            "[::]:80",
            "[::ffff:1.2.3.4]:80",
            "[::ffff:10.0.0.0/104]:1",
            "[::ffff:0:0/96]:1",
            // Ranges of everything, or with an address that no range gives.
            "0.0.0.0/0:443",
            "[::/0]:443",
            "0.0.0.0/1:1",
            "128.0.0.0/1:1",
            "[8000::/1]:1",
            "126.0.0.0/7:1",
            "127.0.0.0/8:1",
            "127.0.0.0/31:1",
            "169.254.0.0/16:80",
            "169.254.169.254/31:80",
            "224.0.0.0/8:1",
            "255.255.255.254/31:1",
            "[fe80::/64]:1",
            "[fc00::/6]:1",
            "[ff02::/16]:1",
            "[::/8]:1",
            "[::/127]:1",
            "[64:ff9b::/96]:80",
            "[64:ff9b:1::/96]:5432",
            "[2002::/16]:1",
            "[2002:a00::/24]:1",
            "[::ffff:0:0:0/96]:1",
            "[::ffff:0:a00:0/104]:1",
        ] {
            assert!(read(t).is_err(), "{t:?}: {:?}", read(t));
            // By a name into a private network, nothing more.
            assert!(connect(Method::ConnectPrivate, t).is_err(), "{t:?}");
        }
        for t in [
            "10.0.0.7:1",
            "10.0.0.0/8:1",
            "[fd00::1]:1",
            "[fd00::/8]:*",
            "127.0.0.1:*",
        ] {
            assert!(connect(Method::ConnectPrivate, t).is_err(), "{t:?}");
        }
    }

    #[test]
    fn what_a_rule_for_listening_names() {
        for (t, addr, port) in [
            ("127.0.0.1:0", "127.0.0.1", 0),
            ("0.0.0.0:8080", "0.0.0.0", 8080),
            ("[::]:80", "::", 80),
            ("[::1]:65535", "::1", 65535),
            ("10.0.0.7:1", "10.0.0.7", 1),
        ] {
            assert_eq!(listen(t).unwrap(), (ip(addr), port));
        }
        for t in [
            "",
            ":",
            ":80",
            ":0",
            "80",
            "0",
            "*",
            "*:80",
            "127.0.0.1",
            "127.0.0.1:",
            "127.0.0.1:*",
            "[::]:*",
            "0.0.0.0:080",
            "0.0.0.0:00",
            "0.0.0.0:+80",
            "0.0.0.0:65536",
            "localhost:80",
            "a.example:80",
            "10.0.0.0/8:80",
            "10.0.0.7/32:80",
            "[fe80::1%eth0]:80",
            "::1:80",
            "[127.0.0.1]:80",
            "[::ffff:127.0.0.1]:80",
            "[::1]",
            "[::1",
            "tcp://127.0.0.1:80",
            "127.1:80",
            " 127.0.0.1:80",
            "127.0.0.1:80 ",
        ] {
            assert!(listen(t).is_err(), "{t:?}");
        }
    }

    /// The lists of the documentation, at their edges.
    #[test]
    fn special_and_private_addresses() {
        for (block, _) in BLOCKS {
            assert!(is_special(block.0) && is_special(last(block)), "{block:?}");
        }
        for block in PRIVATE {
            assert!(is_private(block.0) && is_private(last(block)), "{block:?}");
            assert!(
                !is_special(block.0) && !is_special(last(block)),
                "{block:?}"
            );
        }
        for s in [
            "0.0.0.0",
            "0.255.255.255",
            "127.0.0.1",
            "127.255.255.255",
            "169.254.0.0",
            "169.254.169.254",
            "169.254.255.255",
            "192.0.0.0",
            "192.0.0.170",
            "192.0.0.255",
            "224.0.0.1",
            "239.255.255.255",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fe80::1",
            "febf::1",
            "ff02::1",
            // Metadata services, see `METADATA`.
            "100.100.100.200",
            "168.63.129.16",
            "192.0.0.192",
            "fd00:ec2::254",
            "fd00:ec2::23",
            "fd20:ce::254",
            "fd00:c1::a9fe:a9fe",
            "fd00:42::42",
            "fd00:a9fe:a9fe::1",
            // An IPv4 address in an IPv6 one.
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:100.100.100.200",
            "64:ff9b::169.254.169.254",
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::169.254.169.254",
            "64:ff9b:1:2:3:4:7f00:1",
            "2002:7f00:1::1",
            "2002:a9fe:a9fe::1",
            "2002:a83f:8110::",
            "::ffff:0:7f00:1",
            "::ffff:0:a9fe:a9fe",
            "64:ff9b::192.0.0.192",
            // Of the form that Linux gives itself with a tunnel device.
            "::127.0.0.1",
            "::169.254.169.254",
            "::8.8.8.8",
        ] {
            assert!(is_special(ip(s)), "{s}");
            assert!(!is_ordinary(ip(s)) && out_of_ranges(ip(s)), "{s}");
        }
        for s in [
            "10.0.0.0",
            "10.255.255.255",
            "172.16.0.0",
            "172.31.255.255",
            "192.168.0.0",
            "192.168.255.255",
            "100.64.0.0",
            "100.127.255.255",
            "100.100.100.201",
            "fc00::1",
            "fd00::1",
            "fdff::1",
            "fec0::1",
            "feff:ffff::1",
            "fd00:ec2::1",
            "fd00:a9fe:a9fe::2",
            "::ffff:10.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b:1::192.168.0.1",
            "2002:a00:1::1",
            "2002:ac10::",
            "::ffff:0:a00:1",
        ] {
            assert!(is_private(ip(s)) && !is_special(ip(s)), "{s}");
            assert!(!is_ordinary(ip(s)), "{s}");
        }
        for s in [
            "1.0.0.0",
            "8.8.8.8",
            "9.255.255.255",
            "11.0.0.0",
            "100.63.255.255",
            "100.128.0.0",
            "126.255.255.255",
            "128.0.0.0",
            "169.253.255.255",
            "169.255.0.0",
            "168.63.129.17",
            "172.15.255.255",
            "172.32.0.0",
            "192.167.255.255",
            "192.169.0.0",
            "191.255.255.255",
            "192.0.1.0",
            "192.0.2.1",
            "223.255.255.255",
            "2001:db8::1",
            "2606:4700::1111",
            "fbff::1",
            "fe00::1",
            "fe7f::1",
            "64:ff9a::a00:1",
            "64:ff9b::8.8.8.8",
            "64:ff9b:2::a00:1",
            "2002:808:808::1",
            "::ffff:0:808:808",
            "::ffff:1:a00:1",
            "2003:a00:1::1",
            "::1:0:0",
            "::fffe:127.0.0.1",
        ] {
            assert!(is_ordinary(ip(s)), "{s}");
        }
        for s in [
            "64:ff9b::8.8.8.8",
            "64:ff9b:1::8.8.8.8",
            "2002:808:808::1",
            "::ffff:0:808:808",
            "::ffff:8.8.8.8",
        ] {
            assert!(out_of_ranges(ip(s)), "{s}");
        }
    }

    /// Ranges around, in and beside every address that a range must not give:
    /// those that build give none of them.
    #[test]
    fn no_range_gives_a_special_address() {
        let mut seed = 0x1234_5678_9abc_def1_u64;
        let mut random = |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        let blocks = BLOCKS.iter().map(|(block, _)| *block);
        let blocks = blocks.chain(CARRIERS).chain(PRIVATE);
        let metadata = METADATA.map(|ip| (ip, full(ip)));
        let near: Vec<Block> = blocks.chain(metadata).collect();
        let edges = near.iter().flat_map(|&net| [net.0, last(net)]);
        let edges: Vec<IpAddr> = edges.filter(|ip| out_of_ranges(*ip)).collect();
        let (mut built, mut inside) = (0, 0);
        for i in 0..200_000 {
            let (at, _) = near[random(near.len() as u64) as usize];
            let width = u64::from(full(at));
            let len = random(width + 1) as u8;
            let other = match i % 3 {
                0 => 0,
                _ => 1u128 << (127 - random(width)),
            };
            let first = (bits(at) ^ other) & mask(len);
            let first: IpAddr = match at {
                IpAddr::V4(_) => Ipv4Addr::from((first >> 96) as u32).into(),
                IpAddr::V6(_) => Ipv6Addr::from(first).into(),
            };
            let text = format!("{}:443", as_written(first, Some(len)));
            let Ok((Host::Net(ip, len), _)) = read(&text) else {
                continue;
            };
            built += 1;
            if len == full(ip) {
                continue;
            }
            for block in BLOCKS.iter().map(|(block, _)| *block) {
                assert!(
                    !covers(block, (ip, len)) && !covers((ip, len), block),
                    "{text}"
                );
            }
            inside += edges
                .iter()
                .filter(|e| covers((ip, len), (**e, full(**e))))
                .count();
        }
        // Metadata services and carriers do lie in some, which is why these
        // are asked about by address (see `out_of_ranges`).
        assert!(built > 20_000 && inside > 1_000, "{built} {inside}");
    }

    /// Whatever stands in an error as a rule to write is one that builds.
    #[test]
    fn what_an_error_offers_is_a_rule() {
        let parts = [
            "a.example",
            "10.0.0.7",
            "::1",
            "[",
            "]",
            ":",
            "*",
            "443",
            "0",
            "/",
            "8",
            "%eth0",
            ".",
            "https://",
            "127.0.0.1",
            "fd00::",
            "169.254.169.254",
            "::ffff:",
            "+",
            " ",
            "\u{e9}",
            "0x7f",
            "[::]",
            "0.0.0.0",
            "64:ff9b::a00:7",
            "@",
            "-",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut offers = 0;
        for _ in 0..50_000 {
            let mut t = String::new();
            for _ in 0..seed % 7 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                t += parts[(seed >> 8) as usize % parts.len()];
            }
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            for method in [Method::Connect, Method::ConnectPrivate, Method::Listen] {
                let e = match method {
                    Method::Listen => listen(&t).map(drop),
                    _ => connect(method, &t).map(drop),
                };
                let Err(Wrong { why, fix }) = e else {
                    continue;
                };
                assert!(!why.is_empty() && !fix.is_empty(), "{t:?}");
                // With a rule wherever there should be one.
                let gap = fix.ends_with(' ') || fix.contains("  ") || fix.contains("``");
                assert!(!gap, "{t:?}: {fix}");
                for rule in fix.split('`').skip(1).step_by(2) {
                    let Some((method, target)) = rule.split_once(' ') else {
                        assert!(
                            ["*", "%", "-", "_", "xn--", "connect"].contains(&rule),
                            "{fix}"
                        );
                        continue;
                    };
                    offers += 1;
                    let ip = match method {
                        "listen" => listen(target).map(|(ip, _)| Some(ip)),
                        _ => {
                            let private = method == "connect_private";
                            assert!(private || method == "connect", "{t:?}: {fix}");
                            let method = match private {
                                true => Method::ConnectPrivate,
                                false => Method::Connect,
                            };
                            connect(method, target).map(|(host, _)| match host {
                                Host::Net(ip, len) if len == full(ip) => Some(ip),
                                _ => None,
                            })
                        }
                    };
                    let ip = ip.unwrap_or_else(|e| panic!("{t:?}: {fix}: {e:?}"));
                    assert!(!ip.is_some_and(is_not_offered), "{t:?}: {fix}");
                }
            }
        }
        assert!(offers > 50_000, "{offers}");
    }
}

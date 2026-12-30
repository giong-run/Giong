//! The rules of a grant in their text form, read for `giong sandbox check`.
//!
//! giong has a reader of its own (`src/grant/text.rs` in the runtime), behind
//! a feature that this command is not built with. The two have to take the
//! same texts and mean the same by them: both are tested with those in
//! `tests/manifests/`, and the fuzz target `grant_rules` holds them against
//! each other. What this one does not know is an error too, never skipped.
//! (On Windows this one takes the paths of Unix too, see `path`.)

use std::ffi::OsString;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};

/// A rule of a manifest or a learned file.
#[derive(Clone, Debug)]
pub struct Line {
    /// The number of its line, from 1 on.
    pub line: u32,
    /// What the line says, without its comment.
    pub text: String,
    pub rule: Rule,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Host {
    Name(String),
    /// `.example.com` for `*.example.com`.
    Beneath(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rule {
    /// `connect` and `connect_private` with a name. No port is any.
    Name {
        host: Host,
        port: Option<u16>,
        /// It may lead into a private network.
        private: bool,
    },
    /// `connect` with an address, whose prefix is all of it, or a range.
    Net {
        net: IpAddr,
        prefix: u8,
        port: Option<u16>,
    },
    Unix(PathBuf),
    Listen(IpAddr, u16),
    Files {
        dir: PathBuf,
        write: bool,
    },
    Run(PathBuf),
}

/// The rules of `text`, or the number of the first line that is none, with
/// what is wrong with it.
pub fn parse(text: &str) -> Result<Vec<Line>, (u32, String)> {
    let mut rules = Vec::new();
    for (i, line) in text.split_inclusive('\n').enumerate() {
        let number = i as u32 + 1;
        let line = match line.strip_suffix('\n') {
            Some(line) => line.strip_suffix('\r').unwrap_or(line),
            // The last, without an end.
            None => line,
        };
        let read = words(line).and_then(|(words, end)| match words.is_empty() {
            true => Ok(None),
            false => rule(&words).map(|rule| Some((rule, end))),
        });
        if let Some((rule, end)) = read.map_err(|why| (number, why))? {
            rules.push(Line {
                line: number,
                text: line[..end].trim_matches([' ', '\t']).to_owned(),
                rule,
            });
        }
    }
    Ok(rules)
}

enum Word<'a> {
    Bare(&'a str),
    /// The bytes that stand between the quotes.
    Quoted(Vec<u8>),
}

/// A character that nobody sees in a line, or that changes how it looks.
fn is_unseen(c: char) -> bool {
    matches!(
        u32::from(c),
        0..=0x08
            | 0x0a..=0x1f
            | 0x7f..=0x9f
            | 0x061c
            | 0x200e..=0x200f
            | 0x2028..=0x202e
            | 0x2066..=0x2069
    )
}

/// How wide the space before a word may be, in columns: enough to put words
/// under each other, and not to push one out of what is seen of a line.
const WIDEST: usize = 16;

/// The words of a line, and where they end.
fn words(line: &str) -> Result<(Vec<Word<'_>>, usize), String> {
    if let Some(c) = line.chars().find(|c| is_unseen(*c)) {
        return Err(format!(
            "it has the character U+{:04X} in it, which is not seen or changes how the line looks",
            u32::from(c)
        ));
    }
    let bytes = line.as_bytes();
    let blank = |i: usize| matches!(bytes.get(i), Some(b' ' | b'\t'));
    let ends = |i: usize| i == bytes.len() || blank(i);
    let mut words = Vec::new();
    let mut i = 0;
    loop {
        let mut wide = 0;
        while blank(i) {
            wide += if bytes[i] == b'\t' { 8 } else { 1 };
            i += 1;
        }
        match bytes.get(i) {
            None | Some(b'#') => return Ok((words, i)),
            Some(_) if wide > WIDEST => {
                return Err(format!(
                    "a word is {wide} columns away from what is before it, where it is easily \
                     missed (at most {WIDEST}; a tab is 8)"
                ));
            }
            Some(b'"') => {
                let (path, len) = quoted(&bytes[i + 1..])?;
                i += 1 + len;
                if !ends(i) {
                    return Err("a closing quote is not followed by a space".to_owned());
                }
                words.push(Word::Quoted(path));
            }
            Some(_) => {
                let start = i;
                while !ends(i) {
                    i += 1;
                }
                words.push(Word::Bare(&line[start..i]));
            }
        }
    }
}

/// The path that is written before the next quote in `bytes`, and how long
/// that is with the quote.
fn quoted(bytes: &[u8]) -> Result<(Vec<u8>, usize), String> {
    let digit = |b: Option<&u8>| match b {
        Some(b @ b'0'..=b'9') => Some(b - b'0'),
        Some(b @ b'a'..=b'f') => Some(b - b'a' + 10),
        _ => None,
    };
    let mut path = Vec::new();
    let mut i = 0;
    loop {
        match bytes.get(i) {
            None => return Err("a quote is not closed".to_owned()),
            Some(b'"') => return Ok((path, i + 1)),
            Some(b'\\') => match bytes.get(i + 1) {
                Some(b @ (b'"' | b'\\')) => {
                    path.push(*b);
                    i += 2;
                }
                Some(b'x') => {
                    let digits = (digit(bytes.get(i + 2)), digit(bytes.get(i + 3)));
                    let (Some(high), Some(low)) = digits else {
                        return Err("`\\x` is followed by two digits, 0 to 9 and a to f".to_owned());
                    };
                    let byte = high << 4 | low;
                    if byte == 0 {
                        return Err("no path has a NUL byte in it".to_owned());
                    }
                    if (0x20..0x7f).contains(&byte) {
                        let c = char::from(byte);
                        return Err(format!("`\\x{byte:02x}` is written `{c}`"));
                    }
                    path.push(byte);
                    i += 4;
                }
                _ => return Err("`\\` is followed by `\\`, `\"` or `x`".to_owned()),
            },
            Some(b @ 0x20..=0x7e) => {
                path.push(*b);
                i += 1;
            }
            Some(_) => return Err(NOT_ASCII.to_owned()),
        }
    }
}

const NOT_ASCII: &str = "a path is ASCII: every other byte is written `\\xNN`, in quotes";

fn rule(words: &[Word<'_>]) -> Result<Rule, String> {
    const FIRST: &str =
        "the first word is connect, connect_private, connect_unix, listen, files or run";
    let Some((Word::Bare(method), arguments)) = words.split_first() else {
        return Err(FIRST.to_owned());
    };
    Ok(match (*method, arguments) {
        ("connect", [Word::Bare(to)]) => connect(to)?,
        ("connect_private", [Word::Bare(to)]) => match connect(to)? {
            Rule::Name { host, port, .. } => Rule::Name {
                host,
                port,
                private: true,
            },
            _ => return Err("an address is not looked up: that is a `connect` rule".to_owned()),
        },
        ("connect_unix", [at]) => Rule::Unix(path(at)?),
        ("listen", [Word::Bare(on)]) => listen(on)?,
        ("files", [dir, Word::Bare(access)]) => Rule::Files {
            dir: path(dir)?,
            write: match *access {
                "read-only" => false,
                "read-write" => true,
                _ => return Err("the access is read-only or read-write".to_owned()),
            },
        },
        ("run", [program]) => Rule::Run(path(program)?),
        ("connect" | "connect_private" | "listen", _) => {
            return Err(format!(
                "`{method}` is followed by one host or address with its port, without quotes"
            ))
        }
        ("connect_unix" | "run", _) => {
            return Err(format!(
                "`{method}` is followed by one path, in quotes if it has a space in it"
            ))
        }
        ("files", _) => {
            return Err(
                "`files` is followed by a path, in quotes if it has a space in it, and read-only \
                 or read-write"
                    .to_owned(),
            )
        }
        ("unix", _) => return Err("the rule for a Unix socket is `connect_unix`".to_owned()),
        ("connect_net", _) => {
            return Err("a range is written `connect 10.0.0.0/8:5432`".to_owned());
        }
        ("secret", _) => return Err("a manifest does not hold secrets".to_owned()),
        _ => return Err(FIRST.to_owned()),
    })
}

// ------------------------------------------------------------------ paths

fn path(word: &Word<'_>) -> Result<PathBuf, String> {
    let bytes = match word {
        Word::Quoted(bytes) => bytes.clone(),
        Word::Bare(word) => {
            if !word.is_ascii() {
                return Err(NOT_ASCII.to_owned());
            }
            if word.contains(['"', '#', '\\']) {
                return Err("a path with a quote, `#` or `\\` in it is in quotes".to_owned());
            }
            word.as_bytes().to_vec()
        }
    };
    let text = os_string(bytes).ok_or("the path is not Unicode")?;
    let path = PathBuf::from(&text);
    // A manifest is often for another system than the one that looks at it:
    // Windows takes a path of Unix too, without the `\` that is in a name
    // there and between two here.
    let of_unix = |text: &str| text.starts_with('/') && !text.contains('\\');
    if !path.is_absolute() && !(cfg!(windows) && text.to_str().is_some_and(of_unix)) {
        return Err("the path is not absolute".to_owned());
    }
    // Without `.`, empty names and a slash at the end. (Not by `PathBuf::push`,
    // which takes a name like `c:` for a drive on Windows.)
    let (mut tidy, mut named) = (OsString::new(), false);
    for part in path.components() {
        if named {
            tidy.push(std::path::MAIN_SEPARATOR_STR);
        }
        tidy.push(part);
        named = matches!(part, Component::Normal(_));
    }
    let up = path.components().any(|c| c == Component::ParentDir);
    if up || separated(tidy) != separated(text) {
        return Err(
            "the path has a `.`, a `..` or an empty name in it, or a slash at its end".to_owned(),
        );
    }
    Ok(path)
}

#[cfg(unix)]
fn os_string(bytes: Vec<u8>) -> Option<OsString> {
    use std::os::unix::ffi::OsStringExt;
    Some(OsString::from_vec(bytes))
}

#[cfg(not(unix))]
fn os_string(bytes: Vec<u8>) -> Option<OsString> {
    String::from_utf8(bytes).ok().map(OsString::from)
}

/// A path with one kind of separators: Windows has two.
fn separated(path: OsString) -> OsString {
    match path.to_str() {
        Some(text) if cfg!(windows) => text.replace('/', "\\").into(),
        _ => path,
    }
}

// ------------------------------------------------------ hosts and addresses

/// `text` as a number that is written as numbers are.
fn number<N: std::str::FromStr + ToString>(text: &str) -> Option<N> {
    text.parse::<N>().ok().filter(|n| n.to_string() == text)
}

fn port(text: &str) -> Result<Option<u16>, String> {
    match number(text) {
        _ if text == "*" => Ok(None),
        Some(port) if port != 0 => Ok(Some(port)),
        _ => Err("the port is a number from 1 to 65535, or `*` for any".to_owned()),
    }
}

fn connect(to: &str) -> Result<Rule, String> {
    let (host, port_text) = to
        .rsplit_once(':')
        .ok_or("it has no port (write host:port, or host:* for any)")?;
    let bracketed = host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
    let (addr, prefix) = match bracketed.unwrap_or(host).split_once('/') {
        Some((addr, prefix)) => (addr, Some(prefix)),
        None => (bracketed.unwrap_or(host), None),
    };
    let ip = match bracketed {
        Some(_) => match addr.parse::<Ipv6Addr>() {
            Ok(ip) => Some(IpAddr::V6(ip)),
            Err(_) => return Err("what is in brackets is an IPv6 address".to_owned()),
        },
        None => addr.parse::<Ipv4Addr>().ok().map(IpAddr::V4),
    };
    let port = port(port_text)?;
    match ip {
        Some(ip) => range(ip, prefix).map(|(net, prefix)| Rule::Net { net, prefix, port }),
        None => Ok(Rule::Name {
            host: name(host)?,
            port,
            private: false,
        }),
    }
}

fn name(host: &str) -> Result<Host, String> {
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    let (beneath, name) = match host.strip_prefix("*.") {
        Some(name) => (true, name),
        None => (false, &*host),
    };
    let label = |l: &str| {
        (1..=63).contains(&l.len())
            && l.chars()
                .all(|c| matches!(c, 'a'..='z' | '0'..='9' | '-' | '_'))
    };
    if name.len() > 253 || !name.split('.').all(label) {
        return Err(
            "the host is no name: letters, digits, `-` and `_` with single dots between them, \
             after `*.` for all beneath one (and an IPv6 address is in brackets)"
                .to_owned(),
        );
    }
    let last = name.rsplit('.').next().unwrap_or(name);
    let digits = |l: &str, radix| l.chars().all(|c| c.is_digit(radix));
    if digits(last, 10) || last.strip_prefix("0x").is_some_and(|l| digits(l, 16)) {
        return Err(
            "the host ends with a number, which some resolvers read as an address".to_owned(),
        );
    }
    Ok(match beneath {
        true => Host::Beneath(format!(".{name}")),
        false => Host::Name(host),
    })
}

fn listen(on: &str) -> Result<Rule, String> {
    let wrong = || {
        "a listening address is an IP address, an IPv6 one in brackets, and a port, or 0 for any \
         free one"
            .to_owned()
    };
    let (host, port) = on.rsplit_once(':').ok_or_else(wrong)?;
    let ip: IpAddr = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(host) => host.parse::<Ipv6Addr>().map_err(|_| wrong())?.into(),
        None => host.parse::<Ipv4Addr>().map_err(|_| wrong())?.into(),
    };
    if ip != canonical(ip) {
        return Err(MAPPED.to_owned());
    }
    Ok(Rule::Listen(ip, number(port).ok_or_else(wrong)?))
}

const MAPPED: &str = "an IPv4 address is not written in the form of an IPv6 one";

/// The ranges that no rule touches: this machine, link-local, multicast and
/// reserved addresses.
const NEVER: [(&str, u8); 9] = [
    ("0.0.0.0", 8),
    ("127.0.0.0", 8),
    ("169.254.0.0", 16),
    ("192.0.0.0", 24),
    ("224.0.0.0", 4),
    ("240.0.0.0", 4),
    ("::", 96),
    ("fe80::", 10),
    ("ff00::", 8),
];

/// Ranges whose addresses each stand for an IPv4 one.
const CARRIERS: [(&str, u8); 5] = [
    ("::ffff:0:0", 96),
    ("::ffff:0:0:0", 96),
    ("64:ff9b::", 96),
    ("64:ff9b:1::", 48),
    ("2002::", 16),
];

/// Metadata services, which no range around them gives.
const METADATA: [&str; 9] = [
    "100.100.100.200",
    "168.63.129.16",
    "192.0.0.192",
    "fd00:ec2::254",
    "fd00:ec2::23",
    "fd20:ce::254",
    "fd00:c1::a9fe:a9fe",
    "fd00:42::42",
    "fd00:a9fe:a9fe::1",
];

fn all((ip, prefix): (&str, u8)) -> (IpAddr, u8) {
    (ip.parse().expect("an address"), prefix)
}

fn range(ip: IpAddr, prefix: Option<&str>) -> Result<(IpAddr, u8), String> {
    let full = full(ip);
    let len = match prefix {
        None => full,
        Some(prefix) => number(prefix)
            .filter(|len| *len <= full)
            .ok_or_else(|| format!("the prefix is a number from 0 to {full}"))?,
    };
    let range = (ip, len);
    if len >= 96 && ip.is_ipv6() && ip != canonical(ip) {
        return Err(MAPPED.to_owned());
    }
    if len == full {
        return match ip.is_unspecified() {
            true => Err(format!("{ip} is the address of no host")),
            false => Ok(range),
        };
    }
    if masked(ip, len) != masked(ip, full) {
        return Err(format!(
            "{ip}/{len} is an address and a range: it is one or the other"
        ));
    }
    if len == 0 {
        return Err("there is no rule for every address".to_owned());
    }
    let touches = |block| within(range, block) || within(block, range);
    if NEVER.map(all).into_iter().any(touches) {
        return Err(
            "no range has loopback, link-local, multicast or reserved addresses in it".to_owned(),
        );
    }
    if CARRIERS
        .map(all)
        .into_iter()
        .any(|block| within(range, block))
    {
        return Err("no range gives addresses that stand for IPv4 ones".to_owned());
    }
    Ok(range)
}

fn full(ip: IpAddr) -> u8 {
    if ip.is_ipv4() {
        32
    } else {
        128
    }
}

/// An IPv4-mapped IPv6 address as the IPv4 one.
fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

/// The first `len` bits of `ip`.
fn masked(ip: IpAddr, len: u8) -> u128 {
    let shift = |bits: u128, all: u8| match all - len {
        128 => 0,
        rest => bits >> rest << rest,
    };
    match ip {
        IpAddr::V4(ip) => shift(u32::from(ip).into(), 32),
        IpAddr::V6(ip) => shift(ip.into(), 128),
    }
}

/// All of `inner` is in `outer`.
fn within(inner: (IpAddr, u8), outer: (IpAddr, u8)) -> bool {
    inner.0.is_ipv4() == outer.0.is_ipv4()
        && inner.1 >= outer.1
        && masked(inner.0, outer.1) == masked(outer.0, outer.1)
}

// ---------------------------------------------------------------- matching

/// A rule's port allows the effect's: `*` takes any, and an effect without
/// a port (a name resolved with none) is taken by any rule for the host, as
/// the grant does.
fn port_ok(rule: Option<u16>, effect: Option<u16>) -> bool {
    match (rule, effect) {
        (None, _) | (_, None) => true,
        (Some(r), Some(e)) => r == e,
    }
}

/// `rule` (from the manifest) allows `effect` (from the learned file).
pub fn allows(rule: &Rule, effect: &Rule) -> bool {
    match (rule, effect) {
        (
            Rule::Name {
                host,
                port,
                private,
            },
            Rule::Name {
                host: to,
                port: on,
                private: inside,
            },
        ) => {
            let named = match (host, to) {
                (Host::Beneath(suffix), Host::Name(name)) => {
                    name.len() > suffix.len() && name.ends_with(suffix.as_str())
                }
                // A wildcard in the learned file is allowed only by the same
                // rule.
                (host, to) => host == to,
            };
            named && port_ok(*port, *on) && (*private || !*inside)
        }
        (
            Rule::Net { net, prefix, port },
            Rule::Net {
                net: to,
                prefix: len,
                port: on,
            },
        ) => {
            let to = (
                canonical(*to),
                if canonical(*to) == *to { *len } else { 32 },
            );
            let one = *prefix == full(*net);
            // What no range gives (the rest no range has in it).
            let apart = METADATA.map(|ip| all((ip, 0)).0).contains(&to.0)
                || CARRIERS.map(all).into_iter().any(|block| within(to, block));
            within(to, (*net, *prefix)) && (one || !apart) && port_ok(*port, *on)
        }
        (Rule::Unix(a), Rule::Unix(b)) | (Rule::Run(a), Rule::Run(b)) => same(a, b),
        (Rule::Listen(a, port), Rule::Listen(b, on)) => (a, port) == (b, on),
        (
            Rule::Files { dir, write },
            Rule::Files {
                dir: beneath,
                write: writes,
            },
        ) => (*write || !*writes) && beneath.starts_with(dir),
        _ => false,
    }
}

fn same(a: &Path, b: &Path) -> bool {
    a == b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn corpus(name: &str) -> PathBuf {
        let corpus = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/manifests");
        Path::new(corpus).join(name)
    }

    /// What a rule means, in the words of the shared manifests.
    #[cfg(unix)]
    fn meaning(rule: &Rule) -> String {
        use std::fmt::Write;
        use std::os::unix::ffi::OsStrExt;
        let port = |port: &Option<u16>| match port {
            Some(port) => format!("port {port}"),
            None => "any port".to_owned(),
        };
        let path = |path: &Path| {
            let mut out = String::new();
            for b in path.as_os_str().as_bytes() {
                match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'_' | b'-' => {
                        out.push(char::from(*b));
                    }
                    b => write!(out, "<{b:02x}>").unwrap(),
                }
            }
            out
        };
        match rule {
            Rule::Name {
                host,
                port: on,
                private,
            } => {
                let method = if *private {
                    "connect_private"
                } else {
                    "connect"
                };
                let host = match host {
                    Host::Name(name) => format!("host {name}"),
                    Host::Beneath(suffix) => format!("beneath {}", &suffix[1..]),
                };
                format!("{method} {host} {}", port(on))
            }
            Rule::Net {
                net,
                prefix,
                port: on,
            } => format!("connect net {net} prefix {prefix} {}", port(on)),
            Rule::Unix(at) => format!("connect_unix {}", path(at)),
            Rule::Listen(ip, port) => format!("listen {ip} port {port}"),
            Rule::Files { dir, write } => {
                let access = if *write { "read-write" } else { "read-only" };
                format!("files {access} {}", path(dir))
            }
            Rule::Run(program) => format!("run {}", path(program)),
        }
    }

    /// The manifests that giong reads too mean what is written beside them.
    #[cfg(unix)]
    #[test]
    fn the_shared_manifests_mean_the_same_to_every_reader() {
        let mut files = 0;
        for entry in std::fs::read_dir(corpus("")).unwrap() {
            let file = entry.unwrap().path();
            if file.extension() != Some("rules".as_ref()) {
                continue;
            }
            files += 1;
            let text = std::fs::read_to_string(&file).unwrap();
            let want = std::fs::read_to_string(file.with_extension("meaning")).unwrap();
            let rules = parse(&text).unwrap_or_else(|e| panic!("{file:?}: {e:?}"));
            let said = rules.iter();
            let said = said.map(|r| format!("{} {}\n", r.line, meaning(&r.rule)));
            assert_eq!(said.collect::<String>(), want, "{file:?}");
            // A line alone is the rule it is there.
            for r in rules {
                assert_eq!(parse(&r.text).unwrap()[0].rule, r.rule);
            }
        }
        assert!(files >= 5, "{files}");
    }

    #[cfg(unix)]
    #[test]
    fn the_shared_mistakes_are_refused_by_every_reader() {
        let all = std::fs::read_to_string(corpus("refused.txt")).unwrap();
        let mut texts = 0;
        for wrong in all.lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let (line, escaped) = wrong.split_once(' ').unwrap();
            let mut parts = escaped.split('<');
            let mut text = parts.next().unwrap().as_bytes().to_vec();
            for part in parts {
                let (byte, rest) = part.split_once('>').expect(wrong);
                text.push(u8::from_str_radix(byte, 16).expect(wrong));
                text.extend(rest.as_bytes());
            }
            let e = parse(std::str::from_utf8(&text).unwrap());
            let (at, why) = e.map(|_| ()).expect_err(wrong);
            assert_eq!(at.to_string(), line, "{wrong}: {why}");
            texts += 1;
        }
        assert!(texts > 300, "{texts}");
    }

    /// A rule for addresses allows what giong takes it to allow.
    #[test]
    fn the_shared_list_of_what_rules_give() {
        let all = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/manifests/gives.txt");
        let all = std::fs::read_to_string(all).unwrap();
        let mut lines = 0;
        for line in all.lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let (gives, rest) = line.split_once(' ').unwrap();
            let (rule, addr) = rest.split_once(" -> ").unwrap();
            let addr: std::net::SocketAddr = addr.parse().unwrap();
            let effect = Rule::Net {
                net: addr.ip(),
                prefix: full(addr.ip()),
                port: Some(addr.port()),
            };
            let given = allows(&parse(rule).unwrap()[0].rule, &effect);
            assert_eq!(given, gives == "yes", "{line}");
            lines += 1;
        }
        assert!(lines > 40, "{lines}");
    }

    /// Whoever writes a manifest on Windows for a service on Linux checks it
    /// there.
    #[test]
    fn a_path_of_unix_is_one_on_every_system() {
        let rules = parse("files /srv/data read-only\nfiles /srv/data/a read-only\n").unwrap();
        assert!(allows(&rules[0].rule, &rules[1].rule));
        assert!(!allows(&rules[1].rule, &rules[0].rule));
        for (path, unix, windows) in [
            (r#""/srv/a\\b""#, true, false),
            (r#""C:\\srv""#, false, true),
            ("/srv/c:/a", true, true),
            ("srv", false, false),
            ("/srv/../a", false, false),
            ("/srv/", false, false),
        ] {
            let taken = parse(&format!("run {path}")).is_ok();
            assert_eq!(taken, if cfg!(windows) { windows } else { unix }, "{path}");
        }
    }

    #[test]
    fn bad_lines_name_their_number() {
        assert_eq!(parse("\n\nfiles /a writable\n").unwrap_err().0, 3);
        for bad in [
            "connect example.com",
            "secret KEY to a.example.com:443",
            "listen example.com:80",
            "connect 10.0.0.0/33:*",
        ] {
            assert_eq!(parse(bad).unwrap_err().0, 1, "{bad}");
        }
    }
}

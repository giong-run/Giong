//! `giong sandbox check <manifest> <learned>`: compares the effects a
//! learning run wrote (`GIONG_EFFECTS_LEARN=<learned>`) with the effect
//! manifest the service gives `Builder::effects`, for CI.
//!
//! Both files hold one rule per line, in the words `Grant::rules` prints.
//! The comparison is lexical and follows the grant's own matching: a learned
//! effect is allowed when a manifest rule would allow it (a directory beneath
//! a granted one with as much access, a name a `*.suffix` rule matches, a
//! port a `*` rule takes, an address in a `connect_net` range).

use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};

use giong_json::json;

use super::Command;
use crate::args::Args;
use crate::code::Code;
use crate::report::{Failure, Finding, Report, Severity};

pub const COMMAND: Command = Command {
    name: "sandbox",
    summary: "check the effects a learning run had against the service's effect manifest",
    usage: "giong sandbox check <manifest> <learned>\n\n\
            Fails when the learned file has an effect the manifest does not allow: the \
            service has started to touch a path, a port or a host its manifest does not \
            name, and the sealed process would refuse it. Make the learned file with a run \
            of the service or its tests under GIONG_EFFECTS_LEARN=<learned> (remove the \
            file first: each process adds its lines). Manifest rules that the run did not \
            use are listed too, without failing.\n\n\
            This is about the service while it runs. The sandbox around build scripts and \
            macros is --sandbox of giong check and the other commands that build.",
    flags: &[],
    max_words: 3,
    run,
};

fn run(args: &Args) -> Result<Report, Failure> {
    let (manifest, learned) = match args.words.as_slice() {
        [sub, m, l] if sub == "check" => (m, l),
        [sub, ..] if sub == "check" => {
            return Err(Failure::new(
                Code::USAGE,
                "giong sandbox check needs the manifest and the learned file",
                "write giong sandbox check effects.manifest effects.learned",
            ))
        }
        _ => {
            return Err(Failure::new(
                Code::USAGE,
                "giong sandbox has one command, check",
                "write giong sandbox check effects.manifest effects.learned",
            ))
        }
    };
    let rules = read(manifest)?;
    let effects = read(learned)?;
    let drift = compare(&rules, &effects);

    let mut r = Report::new("sandbox");
    for e in &drift.uncovered {
        r.push(
            Finding::new(
                Code::EFFECTS_DRIFT,
                Severity::Error,
                format!(
                    "the run had an effect the manifest does not allow: {}",
                    e.text
                ),
            )
            .detail("the sealed service would refuse it")
            .fix(format!(
                "if the service needs it, add `{}` to {manifest}; if it should not happen, \
                 find what asked for it",
                e.text
            ))
            .at(learned.as_str(), e.line, 1),
        );
    }
    for u in &drift.unused {
        r.push(
            Finding::new(
                Code::EFFECTS_UNUSED,
                Severity::Info,
                format!("the run did not use the manifest rule {}", u.text),
            )
            .fix(
                "remove it if no other path of the service needs it (a run of the tests may \
                 not reach every path)",
            )
            .at(manifest.as_str(), u.line, 1),
        );
    }
    if drift.uncovered.is_empty() {
        r.line(format!(
            "every one of the {} effects in {learned} is allowed by {manifest}",
            effects.len()
        ));
    }
    r.data("effects", json!(effects.len()));
    r.data("rules", json!(rules.len()));
    r.data(
        "uncovered",
        json!(drift.uncovered.iter().map(|e| &e.text).collect::<Vec<_>>()),
    );
    r.data(
        "unused",
        json!(drift.unused.iter().map(|e| &e.text).collect::<Vec<_>>()),
    );
    Ok(r)
}

/// A line of a manifest or learned file.
#[derive(Clone, Debug)]
struct Line {
    line: u32,
    text: String,
    rule: Rule,
}

#[derive(Clone, Debug, PartialEq)]
enum Host {
    Exact(String),
    /// `.example.com` for `*.example.com`.
    Suffix(String),
}

#[derive(Clone, Debug, PartialEq)]
enum Rule {
    /// `connect name:port`; `None` for `*`.
    Name(Host, Option<u16>),
    /// `connect ip:port`, or `connect_net net/prefix port N` (or `any port`).
    Net(IpAddr, u8, Option<u16>),
    Unix(PathBuf),
    Listen(IpAddr, Option<u16>),
    Files(PathBuf, bool),
    Run(String),
}

fn read(path: &str) -> Result<Vec<Line>, Failure> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        Failure::new(
            Code::EFFECTS_FILE,
            format!("{path} cannot be read: {e}"),
            "give the manifest the service passes to Builder::effects, and the file a run \
             under GIONG_EFFECTS_LEARN wrote",
        )
    })?;
    parse(&text).map_err(|(line, why)| {
        Failure::new(
            Code::EFFECTS_FILE,
            format!("line {line} of {path} is not a rule: {why}"),
            "write one rule per line, as Grant::rules prints them: connect host:port, \
             connect_net 10.0.0.0/8 port 5432 (or any port), unix /path, listen 0.0.0.0:8080, \
             files /dir read-only (or read-write), run /path/to/program",
        )
    })
}

fn parse(text: &str) -> Result<Vec<Line>, (u32, &'static str)> {
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let n = i as u32 + 1;
        let text = raw.split('#').next().unwrap_or("").trim();
        if text.is_empty() {
            continue;
        }
        let rule = parse_rule(text).map_err(|why| (n, why))?;
        out.push(Line {
            line: n,
            text: text.to_string(),
            rule,
        });
    }
    Ok(out)
}

fn parse_rule(text: &str) -> Result<Rule, &'static str> {
    let (word, rest) = text
        .split_once(char::is_whitespace)
        .map_or((text, ""), |(w, r)| (w, r.trim()));
    if rest.is_empty() {
        return Err("the rule needs what it allows after its first word");
    }
    Ok(match word {
        "connect" => match target(rest)? {
            Target::Ip(ip, port) => Rule::Net(ip, full(ip), port),
            Target::Name(host, port) => Rule::Name(host, port),
        },
        "listen" => match target(rest)? {
            Target::Ip(ip, port) => Rule::Listen(canonical(ip), port),
            Target::Name(..) => return Err("a listening address is an IP address and a port"),
        },
        "connect_net" => {
            let mut words = rest.split_whitespace();
            let cidr = words.next().unwrap_or("");
            let (ip, prefix) = cidr.split_once('/').unwrap_or((cidr, ""));
            let ip: IpAddr = ip
                .parse()
                .map_err(|_| "the range is not an address/prefix")?;
            let prefix: u8 = match prefix {
                "" => full(ip),
                p => p.parse().map_err(|_| "the prefix is not a number")?,
            };
            if prefix > full(ip) {
                return Err("the prefix is longer than the address");
            }
            let port = match (words.next(), words.next(), words.next()) {
                (Some("port"), Some(p), None) => Some(
                    p.parse()
                        .map_err(|_| "the port is a number from 0 to 65535")?,
                ),
                (Some("any"), Some("port"), None) => None,
                _ => return Err("the range is followed by port N, or by any port"),
            };
            Rule::Net(ip, prefix, port)
        }
        "unix" => Rule::Unix(lexical(Path::new(rest))),
        "run" => Rule::Run(rest.to_string()),
        "files" => {
            let (dir, access) = rest
                .rsplit_once(char::is_whitespace)
                .ok_or("write files /dir read-only, or files /dir read-write")?;
            let write = match access {
                "read-only" => false,
                "read-write" => true,
                _ => return Err("the access is read-only or read-write"),
            };
            Rule::Files(lexical(Path::new(dir.trim_end())), write)
        }
        "secret" => return Err("a manifest does not hold secrets"),
        _ => return Err("the first word is connect, connect_net, unix, listen, files or run"),
    })
}

enum Target {
    Ip(IpAddr, Option<u16>),
    Name(Host, Option<u16>),
}

fn target(t: &str) -> Result<Target, &'static str> {
    let (host, port) = match t.strip_prefix('[') {
        Some(rest) => rest
            .split_once("]:")
            .ok_or("an IPv6 address is written [address]:port")?,
        None => t
            .rsplit_once(':')
            .ok_or("it has no port (write host:port, or host:* for any)")?,
    };
    let port = match port {
        "*" => None,
        p => Some(
            p.parse()
                .map_err(|_| "the port is a number from 0 to 65535 or *")?,
        ),
    };
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(Target::Ip(canonical(ip), port));
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host.contains(char::is_whitespace) {
        return Err("the host is not a valid host name");
    }
    Ok(match host.strip_prefix("*.") {
        Some(rest) => Target::Name(Host::Suffix(format!(".{rest}")), port),
        None => Target::Name(Host::Exact(host), port),
    })
}

fn full(ip: IpAddr) -> u8 {
    if ip.is_ipv4() {
        32
    } else {
        128
    }
}

fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

fn in_net(ip: IpAddr, net: IpAddr, prefix: u8) -> bool {
    match (canonical(ip), canonical(net)) {
        (IpAddr::V4(a), IpAddr::V4(n)) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            u32::from(a) & mask == u32::from(n) & mask
        }
        (IpAddr::V6(a), IpAddr::V6(n)) => {
            let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            u128::from(a) & mask == u128::from(n) & mask
        }
        _ => false,
    }
}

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
fn allows(rule: &Rule, effect: &Rule) -> bool {
    match (rule, effect) {
        (Rule::Name(h, rp), Rule::Name(Host::Exact(name), ep)) => {
            port_ok(*rp, *ep)
                && match h {
                    Host::Exact(x) => x == name,
                    Host::Suffix(s) => name.len() > s.len() && name.ends_with(s.as_str()),
                }
        }
        // A wildcard in the learned file is allowed only by the same rule.
        (Rule::Name(h, rp), Rule::Name(eh @ Host::Suffix(_), ep)) => h == eh && port_ok(*rp, *ep),
        (Rule::Net(net, prefix, rp), Rule::Net(ip, eprefix, ep)) => {
            eprefix >= prefix && in_net(*ip, *net, *prefix) && port_ok(*rp, *ep)
        }
        (Rule::Unix(a), Rule::Unix(b)) => a == b,
        (Rule::Listen(a, rp), Rule::Listen(b, ep)) => a == b && port_ok(*rp, *ep),
        (Rule::Files(dir, w), Rule::Files(edir, ew)) => (*w || !*ew) && edir.starts_with(dir),
        (Rule::Run(a), Rule::Run(b)) => a == b,
        _ => false,
    }
}

struct Drift {
    /// Learned effects no manifest rule allows, each once.
    uncovered: Vec<Line>,
    /// Manifest rules no learned effect needed.
    unused: Vec<Line>,
}

fn compare(rules: &[Line], effects: &[Line]) -> Drift {
    let mut used = vec![false; rules.len()];
    let mut uncovered: Vec<Line> = Vec::new();
    for e in effects {
        let mut covered = false;
        for (i, r) in rules.iter().enumerate() {
            if allows(&r.rule, &e.rule) {
                used[i] = true;
                covered = true;
            }
        }
        if !covered && !uncovered.iter().any(|u| u.rule == e.rule) {
            uncovered.push(e.clone());
        }
    }
    let unused = rules
        .iter()
        .zip(used)
        .filter(|(_, used)| !used)
        .map(|(r, _)| r.clone())
        .collect();
    Drift { uncovered, unused }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drift(manifest: &str, learned: &str) -> (Vec<String>, Vec<String>) {
        let d = compare(&parse(manifest).unwrap(), &parse(learned).unwrap());
        (
            d.uncovered.into_iter().map(|l| l.text).collect(),
            d.unused.into_iter().map(|l| l.text).collect(),
        )
    }

    #[test]
    fn learned_effects_are_matched_as_the_grant_matches_them() {
        let manifest = "\
            # the service\n\
            files /srv/data read-write\n\
            files /etc/ssl read-only\n\
            listen 0.0.0.0:8080\n\
            connect *.example.com:443\n\
            connect db.internal:*\n\
            connect_net 10.0.0.0/8 port 5432\n\
            run /usr/bin/convert\n\
            unix /run/app.sock\n";
        let learned = "\
            files /srv/data/cache read-write\n\
            files /etc/ssl/certs read-only\n\
            listen 0.0.0.0:8080\n\
            connect api.example.com:443\n\
            connect db.internal:5432\n\
            connect 10.1.2.3:5432\n\
            run /usr/bin/convert\n\
            unix /run/app.sock\n";
        assert_eq!(drift(manifest, learned), (vec![], vec![]));
    }

    #[test]
    fn drift_is_found_and_unused_rules_listed() {
        let manifest = "files /srv/data read-only\nconnect *.example.com:443\nrun /bin/true\n";
        let learned = "\
            files /srv/data read-write\n\
            files /srv read-only\n\
            connect example.com:443\n\
            connect api.example.com:80\n\
            connect api.example.com:443\n\
            listen [::]:8080\n\
            listen [::]:8080\n";
        let (uncovered, unused) = drift(manifest, learned);
        assert_eq!(
            uncovered,
            [
                "files /srv/data read-write",
                "files /srv read-only",
                "connect example.com:443",
                "connect api.example.com:80",
                "listen [::]:8080",
            ]
        );
        // The read-only rule allowed none of the effects on its directory.
        assert_eq!(unused, ["files /srv/data read-only", "run /bin/true"]);
    }

    #[test]
    fn lookalike_paths_and_ranges_are_not_beneath() {
        let manifest = "files /srv/data read-write\nconnect_net 10.0.0.0/8 any port\n";
        let learned =
            "files /srv/database read-only\nconnect 11.0.0.1:1\nconnect_net 10.0.0.0/7 any port\n";
        let (uncovered, _) = drift(manifest, learned);
        assert_eq!(uncovered.len(), 3, "{uncovered:?}");
    }

    #[test]
    fn bad_lines_name_their_number() {
        assert_eq!(parse("\n\nfiles /a writable\n").unwrap_err().0, 3);
        assert!(parse("connect example.com").is_err());
        assert!(parse("secret KEY to a.example.com:443").is_err());
        assert!(parse("listen example.com:80").is_err());
        assert!(parse("connect_net 10.0.0.0/33 any port").is_err());
    }
}

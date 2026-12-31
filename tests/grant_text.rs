//! The rules of a grant as people write them (`grants`): each error
//! with its line and with something to write that works, texts that add up, and
//! where names lead that somebody else answers for. How any path or rule reads
//! back is tested in src/grant/text.rs and src/grant/net.rs, with the texts of
//! tests/manifests/, which giong-cli reads too.
#![cfg(feature = "grants")]

use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};

use giong::error::{self, Code};
#[cfg(feature = "unstable-grants")]
use giong::grant::Secret;
use giong::grant::{self, Access, Effect, Grant};
use giong::net::{Resolver, ResolverConfig};

#[cfg(target_os = "linux")]
#[path = "common/inside.rs"]
mod inside;

/// Runs `work` under `grant`.
fn under<T>(grant: &Grant, work: impl Future<Output = T>) -> T {
    giong::block_on(grant.scope(|| work))
}

fn grant_of(text: &str) -> Grant {
    let grant = Grant::builder("text").rules(text).build();
    grant.unwrap_or_else(|e| panic!("{text:?}: {e}"))
}

/// The error of `text`, which is no manifest: its code, and from the label to
/// the address of its page.
fn refused(text: &str) -> String {
    let e = Grant::builder("t").rules(text).build();
    said(e.expect_err(text))
}

fn said(e: io::Error) -> String {
    assert_eq!(error::code(&e), Some(Code::GrantInvalid), "{e}");
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
    let said = e.to_string();
    let said = said.strip_prefix("GIONG-E0059: grant \"t\": ").unwrap();
    let said = said.split(". See https://").next().unwrap();
    assert!(!said.contains(" See "), "without a full stop: {said}");
    said.to_owned()
}

/// Every rule that `message` says to write, in backticks, can be written:
/// how many those are.
fn builds_what_it_says(message: &str) -> usize {
    let (_, fix) = message.split_once(" Fix: ").expect("a fix");
    let mut rules = 0;
    for rule in fix.split('`').skip(1).step_by(2) {
        let method = rule.split(' ').next().unwrap();
        let known = [
            "connect",
            "connect_private",
            "connect_unix",
            "listen",
            "files",
            "run",
        ];
        if !known.contains(&method) || !rule.contains(' ') {
            continue;
        }
        rules += 1;
        if let Err(e) = Grant::builder("fix").rules(rule).build() {
            // The directory or the program of an example.
            let e = e.to_string();
            let known = ["cannot be opened", "there is no such file"];
            assert!(known.iter().any(|why| e.contains(why)), "{e} in {message}");
        }
    }
    rules
}

/// What each mistake is answered with: the reason, and what to write.
#[test]
fn every_mistake_says_what_to_write() {
    const HOSTS_OR_RANGES: &str =
        "name the hosts (`connect api.example.com:443`), or the ranges they are in \
         (`connect 10.0.0.0/8:443`)";
    const HOSTS_OR_NARROWER: &str =
        "name the hosts (`connect api.example.com:443`), or narrower ranges \
         (`connect 10.0.0.0/8:443`)";
    const PORT: &str =
        "write a number from 1 to 65535, without a sign or a zero before it, or `*` for any port: \
         `connect a.example:443`";
    const FROM_THE_ROOT: &str =
        "write the whole path, from the root of the file system: a rule has no `~` and no \
         variables, and holds wherever the service is started";
    const NO_PATH: &str =
        "write the path from the root of the file system, in quotes if it has a space in it";
    const LISTEN: &str =
        "write `listen 127.0.0.1:8080` for this machine alone, `listen 0.0.0.0:8080` for every \
         IPv4 address of it, or `listen [::]:8080` for every IPv6 one";
    const KNOWN: &str =
        "start the line with connect, connect_private, connect_unix, listen, files or run, in \
         lower case and without quotes";
    let mistakes = [
        // Hosts and ports.
        (
            "connect",
            "it has no port",
            "write `connect api.example.com:443`",
        ),
        (
            "connect a.example",
            "it has no port",
            "write `connect a.example:443`, or `connect a.example:*` for any port",
        ),
        ("connect a.example:0", "`0` is no port", PORT),
        ("connect a.example:+443", "`+443` is no port", PORT),
        ("connect a.example:0443", "`0443` is no port", PORT),
        ("connect a.example:https", "`https` is no port", PORT),
        ("connect a.example:443#x", "`443#x` is no port", PORT),
        (
            "connect https://a.example/x",
            "it is a URL",
            "write the host and the port: `connect a.example:443`",
        ),
        (
            "connect http://a.example/x",
            "it is a URL",
            "write the host and the port: `connect a.example:80`",
        ),
        (
            "connect *:443",
            "there is no rule for every host",
            "name the hosts, or write `connect *.example.com:443` for all of a domain",
        ),
        (
            "connect foo*.example:443",
            "`*` stands for whole names at the start alone",
            "write `connect *.example.com:443` for every name beneath example.com",
        ),
        (
            "connect vi\u{1ec7}t.example:443",
            "the name is not ASCII",
            "write its `xn--` form, which is what is looked up",
        ),
        (
            "connect a..example:443",
            "`a..example` is no host name",
            "write letters, digits, `-` and `_` with single dots between them, as in \
             `connect api.example.com:443`",
        ),
        (
            "connect 127.1:80",
            "its last part is a number, which some resolvers read as an address",
            "write an address as four numbers from 0 to 255, as in `connect 10.0.0.7:80`",
        ),
        (
            "connect a.example:443 b.example:443",
            "`b.example:443` is a word too many",
            "write one rule a line, with one host and port: `connect a.example:443`",
        ),
        (
            "connect \"a.example:443\"",
            "only a path is written in quotes",
            "write the host and the port without them",
        ),
        // Addresses and ranges.
        (
            "connect 0.0.0.0/0:443",
            "there is no rule for every address",
            HOSTS_OR_RANGES,
        ),
        (
            "connect [::/0]:443",
            "there is no rule for every address",
            HOSTS_OR_RANGES,
        ),
        (
            "connect 127.0.0.0/8:80",
            "it lies in loopback addresses (127.0.0.0/8), which no range gives",
            "name the one address: `connect 127.0.0.1:80`",
        ),
        (
            "connect 0.0.0.0/1:443",
            "it reaches into 0.0.0.0/8, this machine, which no range gives",
            HOSTS_OR_NARROWER,
        ),
        (
            "connect 169.254.0.0/16:80",
            "it lies in link-local addresses (169.254.0.0/16), which no range gives",
            HOSTS_OR_NARROWER,
        ),
        (
            "connect [fe80::/64]:80",
            "it lies in link-local addresses (fe80::/10), which no range gives",
            HOSTS_OR_NARROWER,
        ),
        (
            "connect [2002:a00::/24]:80",
            "its addresses stand for IPv4 ones, and no range gives those",
            "name the host (`connect api.example.com:443`), or the one address",
        ),
        (
            "connect 10.0.0.7/8:5432",
            "10.0.0.7/8 says one address and a range",
            "write `connect 10.0.0.7:5432` for the address, or `connect 10.0.0.0/8:5432` for the \
             range",
        ),
        (
            "connect 169.254.169.254/16:80",
            "169.254.169.254/16 says one address and a range",
            "write the address alone, without a prefix",
        ),
        (
            "connect 10.0.0.0/33:80",
            "`/33` is no prefix of an IPv4 address",
            "write a number from 0 to 32 after the slash, as in `connect 10.0.0.0/8:443`",
        ),
        (
            "connect 0.0.0.0:80",
            "0.0.0.0 is the address of no host",
            "for this machine write `connect 127.0.0.1:80`",
        ),
        (
            "connect ::1:443",
            "an IPv6 address needs brackets, to tell it from the port",
            "write `connect [::1]:443`",
        ),
        (
            "connect [::ffff:10.0.0.7]:80",
            "it is an IPv4 address in the form of an IPv6 one",
            "write `connect 10.0.0.7:80`",
        ),
        (
            "connect [fd00::1%eth0]:80",
            "an interface (`%`) is no part of a rule, which is for the address on any",
            "write `connect [fd00::1]:80`",
        ),
        (
            "connect_private 10.0.0.7:5432",
            "an address is not looked up",
            "write `connect 10.0.0.7:5432`",
        ),
        (
            "connect_private 10.0.0.0/8:5432",
            "an address is not looked up",
            "write `connect 10.0.0.0/8:5432`",
        ),
        // Listening.
        (
            "listen [::]:*",
            "`*` is no port to listen on",
            "write the port, or 0 for any free one: `listen [::]:0`",
        ),
        (
            "listen localhost:8080",
            "a rule for listening names an address and no host",
            "write `listen 127.0.0.1:8080`",
        ),
        ("listen :8080", "it has no address", LISTEN),
        ("listen 8080", "it has no address", LISTEN),
        (
            "listen 10.0.0.0/8:80",
            "it is a range, or names an interface, and a socket is bound to one address",
            "write `listen 10.0.0.0:80`",
        ),
        (
            "listen [::ffff:127.0.0.1]:80",
            "it is an IPv4 address in the form of an IPv6 one",
            "write `listen 127.0.0.1:80`",
        ),
        // Words that are no rule.
        (
            "deny /etc",
            "`deny` is no rule that this version knows",
            KNOWN,
        ),
        (
            "Connect a.example:443",
            "`Connect` is no rule that this version knows",
            KNOWN,
        ),
        (
            "connect_net 10.0.0.0/8 port 5432",
            "a range goes into a `connect` rule",
            "write `connect 10.0.0.0/8:5432`",
        ),
        (
            "connect_net 0.0.0.0/0 any port",
            "a range goes into a `connect` rule",
            HOSTS_OR_RANGES,
        ),
        (
            "label web",
            "the label is not in the text: whoever writes that would choose the name under which \
             its refusals are logged",
            "leave the line out, and give the label to `Grant::builder`",
        ),
        (
            "audit",
            "audit mode is not in the text: whoever writes that could switch refusing off",
            "leave the line out, and call `GrantBuilder::audit` where the grant is built",
        ),
        (
            "secret KEY to a.example:443",
            "a text does not hold a secret",
            "leave the line out, and add the secret with `GrantBuilder::secret` where the grant \
             is built (giong's feature `unstable-grants`)",
        ),
        // Characters that are not seen.
        (
            "# \u{202e}",
            "it has the character U+202E in it, which is not seen or changes how the line looks",
            "take it out; in a path it is written \\xe2\\x80\\xae, in quotes",
        ),
        (
            "\u{feff}connect a.example:443",
            "it starts with a byte order mark",
            "save the text as UTF-8 without one",
        ),
    ];
    // Paths, which are others on Windows.
    let paths = [
        (
            "unix /run/app.sock",
            "the rule for a Unix socket is `connect_unix`",
            "write `connect_unix /run/app.sock`",
        ),
        (
            "files /srv/app",
            "it does not say read-only or read-write",
            "write `files /srv/app read-only`",
        ),
        (
            "files /srv/app writable",
            "`writable` is no access",
            "write `files /srv/app read-only` or `files /srv/app read-write`",
        ),
        (
            "files /srv/my docs read-only",
            "a space ends the path",
            "write `files \"/srv/my docs\" read-only`",
        ),
        (
            "files /srv/caf\u{e9} read-only",
            "`\u{e9}` in the path is not ASCII",
            "write `files \"/srv/caf\\xc3\\xa9\" read-only`",
        ),
        (
            "run /opt/c#/bin/tool",
            "a path with `#` in it needs quotes",
            "write `run \"/opt/c#/bin/tool\"`",
        ),
        (
            "files \"/srv/\\x41\" read-only",
            "`\\x41` is `A`, which is not written so",
            "write `files /srv/A read-only`",
        ),
        (
            "files \"/srv/a read-only",
            "a quote is not closed",
            "write `files /srv/a read-only`",
        ),
        (
            "files /srv/ read-only",
            "the path ends with a slash, as one joined with an empty name does",
            "write `files /srv read-only`",
        ),
        (
            "files /srv//a read-only",
            "the path has an empty name in it",
            "write `files /srv/a read-only`",
        ),
        (
            "files /srv/./a read-only",
            "the path has a `.` in it",
            "write `files /srv/a read-only`",
        ),
        (
            "files /srv/../a read-only",
            "the path has a `..` in it",
            "write the path it leads to, without the `..`",
        ),
        (
            "files ~/a read-only",
            "the path is not absolute",
            FROM_THE_ROOT,
        ),
        (
            "run giong-none",
            "`giong-none` is looked up in PATH, which can change",
            "write the path of the program, as in `run /usr/bin/wc`",
        ),
        ("run ./wc", "the path is not absolute", FROM_THE_ROOT),
        ("files \"\" read-only", "the path is empty", FROM_THE_ROOT),
        (
            "files \"/srv/\\x00\" read-only",
            "no path has a NUL byte, `\\x00`, in it",
            NO_PATH,
        ),
        ("run", "it names no path", NO_PATH),
        (
            "run /usr/bin/git status",
            "a rule for a program cannot limit its arguments, and a space ends the path",
            "write `run /usr/bin/git`; if the space is in the path, `run \"/usr/bin/git status\"`",
        ),
        (
            "files /srv/docs                                        read-write",
            "`read-write` is 40 columns away from what is before it, where it is easily missed \
             (at most 16; a tab is 8)",
            "write `files /srv/docs read-write`",
        ),
        (
            "files \"/srv/a  b\"                    read-write",
            "`read-write` is 20 columns away from what is before it, where it is easily missed \
             (at most 16; a tab is 8)",
            "write `files \"/srv/a  b\" read-write`",
        ),
        (
            "connect a.example:1                    b.example:1",
            "`b.example:1` is 20 columns away from what is before it, where it is easily missed \
             (at most 16; a tab is 8)",
            "write one space before it",
        ),
        (
            "connect_unix /run/my app.sock",
            "a space ends the path",
            "write `connect_unix \"/run/my app.sock\"`",
        ),
    ];
    let paths = paths.iter().filter(|_| cfg!(unix));
    let mut offered = 0;
    for (n, (rule, why, fix)) in mistakes.iter().chain(paths).enumerate() {
        // After some lines that are right.
        let before = ["", "connect a.example:1\n", "# a\r\n\r\n", "\n\n  # b\n"][n % 4];
        let line = 1 + before.matches('\n').count();
        let shown = rule
            .replace('\u{202e}', "\\u{202e}")
            .replace('\u{feff}', "\\u{feff}");
        let want = format!("line {line}, `{shown}`: {why}. Fix: {fix}");
        for after in ["", "\n", " \r\nlisten 127.0.0.1:0"] {
            assert_eq!(refused(&format!("{before}{rule}{after}")), want);
        }
        offered += builds_what_it_says(&want);
    }
    let least = if cfg!(unix) { 50 } else { 45 };
    assert!(offered > least, "{offered}");
}

/// What code gives to the builder is told the same, without a line.
#[test]
fn a_mistake_in_code_is_told_as_in_a_text() {
    #[cfg(feature = "unstable-grants")]
    let secret = Secret::new("KEY", "never shown");
    let builder = || Grant::builder("t").connect("a.example:1");
    for (grant, want) in [
        (
            builder().connect("10.0.0.7/8:5432"),
            "`connect 10.0.0.7/8:5432`: 10.0.0.7/8 says one address and a range. Fix: write \
             `connect 10.0.0.7:5432` for the address, or `connect 10.0.0.0/8:5432` for the range",
        ),
        (
            builder().connect_private("10.0.0.7:5432"),
            "`connect_private 10.0.0.7:5432`: an address is not looked up. Fix: write \
             `connect 10.0.0.7:5432`",
        ),
        (
            builder().listen("0.0.0.0:*"),
            "`listen 0.0.0.0:*`: `*` is no port to listen on. Fix: write the port, or 0 for any \
             free one: `listen 0.0.0.0:0`",
        ),
        // One argument is one rule, whatever is in it.
        (
            builder().connect("a.example:443\nrun /bin/sh"),
            "`connect a.example:443\\nrun /bin/sh`: `443\\nrun /bin/sh` is no port. Fix: write a \
             number from 1 to 65535, without a sign or a zero before it, or `*` for any port: \
             `connect a.example:443`",
        ),
        #[cfg(feature = "unstable-grants")]
        (
            builder().secret(&secret, "10.0.0.7:443"),
            "`secret KEY to 10.0.0.7:443`: a secret is bound to a host name, which the \
             connection's certificate is checked against, and not to an address. Fix: write the \
             name of the host",
        ),
    ] {
        assert_eq!(said(grant.build().unwrap_err()), want);
        builds_what_it_says(want);
    }
    if cfg!(unix) {
        // The name of a tenant that is empty: this is the directory of all.
        let tenants = std::path::Path::new("/srv/tenants").join("");
        let grant = builder().files(tenants, Access::ReadWrite);
        assert_eq!(
            said(grant.build().unwrap_err()),
            "`files /srv/tenants/ read-write`: the path ends with a slash, as one joined with an \
             empty name does. Fix: write `files /srv/tenants read-write`"
        );
    }
}

/// Each check goes through the rules, and nobody reads a manifest of more.
#[test]
fn a_grant_has_at_most_1024_rules() {
    let rules = |n: usize| -> String {
        let port = 1..=n;
        port.map(|port| format!("connect a.example:{port}\n"))
            .collect()
    };
    let grant = grant_of(&rules(1024));
    assert_eq!(grant.rules(), rules(1024));
    // A refusal names some of them.
    let ask = || async { grant::check(Effect::connect("192.0.2.1:1".parse().unwrap())) };
    let e = giong::block_on(grant.scope(ask)).unwrap_err().to_string();
    assert!(e.contains("a.example:8 and 1016 more. Fix: "), "{e}");
    let more = "it has more than 1024 rules. Fix: grant the directory that ";
    for text in [
        rules(1025),
        rules(1025) + "nonsense",
        "run /a\n".repeat(10_000),
    ] {
        assert!(refused(&text).starts_with(more), "{}", refused(&text));
    }
    let both = Grant::builder("t").rules(&rules(1024)).listen("[::1]:1");
    assert!(said(both.build().unwrap_err()).starts_with(more));
}

/// A label is what refusals are found by.
#[test]
fn a_grant_has_a_label_that_can_be_seen() {
    for label in ["", "a\nb", "a\tb", "a\u{202e}b", "\0"] {
        let e = Grant::builder(label).build().unwrap_err();
        assert_eq!(error::code(&e), Some(Code::GrantInvalid), "{e}");
        assert!(
            !e.to_string().contains(['\n', '\t', '\u{202e}', '\0']),
            "{e}"
        );
    }
    Grant::builder("plugin:th\u{1edd}i ti\u{1ebf}t")
        .build()
        .unwrap();
}

/// Texts add up, with each other and with rules in code, and each counts its
/// own lines. The text of a grant makes the same grant.
#[test]
fn texts_add_up() {
    let shared = "# what every plug-in may\nconnect log.example:443\n";
    let own = "connect API.weather.example:443\r\nlisten 127.0.0.1:0";
    let both = Grant::builder("both").rules(shared).rules(own);
    let both = both.connect_private("*.internal:5432").build().unwrap();
    let rules = both.rules();
    let mut lines: Vec<&str> = rules.lines().collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            "connect api.weather.example:443",
            "connect log.example:443",
            "connect_private *.internal:5432",
            "listen 127.0.0.1:0",
        ]
    );
    assert!(rules.ends_with('\n'));
    assert_eq!(grant_of(&rules).rules(), rules);
    assert_eq!(grant_of("").rules(), "");
    assert_eq!(grant_of("  # nothing\n\n").rules(), "");

    let e = Grant::builder("t")
        .rules(shared)
        .rules("\nconnect a\n")
        .build();
    assert!(said(e.unwrap_err()).starts_with("line 2, `connect a`: "));
}

/// Addresses that a name may lead to: those that every rule for it gives,
/// those that `connect_private` gives, and those that none does.
const ORDINARY: [&str; 5] = [
    "192.0.2.7",
    "2001:db8::7",
    // As a DNS64 leads there, for a network without IPv4.
    "64:ff9b::192.0.2.7",
    "2002:c000:207::1",
    "::ffff:0:c000:207",
];
const PRIVATE: [&str; 12] = [
    "10.0.0.7",
    "172.16.0.1",
    "172.31.255.255",
    "192.168.1.1",
    "100.64.0.1",
    "fd00::7",
    "::ffff:10.0.0.7",
    "64:ff9b::10.0.0.7",
    "64:ff9b:1::10.0.0.7",
    "2002:a00:7::1",
    "2002:c0a8:101::",
    "::ffff:0:a00:7",
];
const SPECIAL: [&str; 25] = [
    "127.0.0.1",
    "127.1.2.3",
    "0.0.0.0",
    "224.0.0.1",
    "255.255.255.255",
    "169.254.169.254",
    "100.100.100.200",
    "168.63.129.16",
    "192.0.0.192",
    "192.0.0.10",
    "::1",
    "::",
    "fe80::1",
    "ff02::1",
    "fd00:ec2::254",
    "fd20:ce::254",
    "fd00:a9fe:a9fe::1",
    "::ffff:127.0.0.1",
    "::ffff:169.254.169.254",
    "64:ff9b::127.0.0.1",
    "64:ff9b:1::169.254.169.254",
    "2002:7f00:1::1",
    "::ffff:0:7f00:1",
    "::ffff:0:a9fe:a9fe",
    "::127.0.0.1",
];

/// Looks `name.example` up under `grant`, where it leads to `ips`, and says
/// which of them the work gets, and may connect to on port 443.
fn led(grant: &Grant, ips: &[&str]) -> io::Result<Vec<IpAddr>> {
    let hosts: String = ips
        .iter()
        .map(|ip| format!("{ip} name.example\n"))
        .collect();
    let resolver = Resolver::new(ResolverConfig::parse("", &hosts));
    under(grant, async {
        let found = resolver.lookup_ip("name.example").await;
        for ip in ips {
            let ip: IpAddr = ip.parse().unwrap();
            let reached = grant::check(Effect::connect(SocketAddr::new(ip, 443)));
            let ip = match ip {
                IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
                _ => ip,
            };
            let mut found = found.iter().flatten();
            let given = found.any(|f| *f == ip || f.to_string() == format!("::ffff:{ip}"));
            assert_eq!(reached.is_ok(), given, "{ip}: {found:?}");
            // On the port of the rule alone.
            let other = grant::check(Effect::connect(SocketAddr::new(ip, 80)));
            assert!(other.is_err(), "{ip}");
        }
        found
    })
}

/// The address `ip` is refused to the name, and the refusal says the rule
/// that would give it, or for what a forged request asks for that there is
/// none to be had here.
fn not_led(rule: &str, ip: &str) {
    let e = led(&grant_of(rule), &[ip]).expect_err(ip);
    assert_eq!(error::code(&e), Some(Code::GrantDenied), "{e}");
    let e = e.to_string();
    assert!(e.contains("connect to name.example: it leads to "), "{e}");
    let (_, fix) = e.split_once(" Fix: ").unwrap();
    let rules: Vec<&str> = fix.split('`').skip(1).step_by(2).collect();
    match rules[..] {
        // An address of this machine: a lookup by itself has no port.
        [advised] => {
            let ports = advised.replace(":*", ":443");
            let given = led(&grant_of(&format!("{rule}\n{ports}")), &[ip]);
            assert_eq!(
                given.unwrap_or_else(|again| panic!("{again} by {e}")).len(),
                1
            );
        }
        _ => {
            assert!(rules.is_empty() && e.contains("forged request"), "{e}");
        }
    }
}

/// Whoever answers for a granted name does not choose a host inside for the
/// work: that takes a word in the rule. Nor this machine, or what hands out
/// its credentials, with any word.
#[test]
fn a_name_leads_where_its_rule_says() {
    let plain = "connect name.example:443";
    let private = "connect_private name.example:443";
    let beneath = "connect_private *.example:443";
    for ip in ORDINARY {
        for rule in [plain, private, beneath] {
            assert_eq!(
                led(&grant_of(rule), &[ip]).unwrap().len(),
                1,
                "{rule}: {ip}"
            );
        }
    }
    for ip in PRIVATE {
        not_led(plain, ip);
        for rule in [private, beneath] {
            assert_eq!(
                led(&grant_of(rule), &[ip]).unwrap().len(),
                1,
                "{rule}: {ip}"
            );
        }
    }
    for ip in SPECIAL {
        for rule in [plain, private, beneath] {
            not_led(rule, ip);
        }
    }
    // One rule of a name is enough, and each grant in force needs one.
    let both = grant_of(&format!("{plain}\n{private}"));
    assert!(led(&both, &["10.0.0.7"]).is_ok());
    for (outer, inner, gives) in [
        (private, private, true),
        (plain, private, false),
        (private, plain, false),
        (
            plain,
            "connect 10.0.0.0/8:443\nconnect name.example:443",
            false,
        ),
    ] {
        let resolver = Resolver::new(ResolverConfig::parse("", "10.0.0.7 name.example"));
        let inner = grant_of(inner);
        let found = under(&grant_of(outer), async {
            inner.scope(|| resolver.lookup_ip("name.example")).await
        });
        assert_eq!(found.is_ok(), gives, "{outer} around");
    }
    // A range that holds the address, beside the name, does as well.
    let range = grant_of("connect name.example:443\nconnect 10.0.0.0/8:443");
    assert!(led(&range, &["10.0.0.7"]).is_ok());
    // It gives no metadata service, and no other form of an address in it.
    let range = "connect name.example:443\nconnect 100.64.0.0/10:443\nconnect 10.0.0.0/8:443";
    for ip in ["100.100.100.200", "64:ff9b::10.0.0.7"] {
        assert!(led(&grant_of(range), &[ip]).is_err(), "{ip}");
    }
}

/// Of the answers for a name those that its rule does not give are left out,
/// and the others stand.
#[test]
fn of_mixed_answers_the_allowed_ones_stand() {
    let mixed = ["10.0.0.7", "192.0.2.7", "127.0.0.1", "169.254.169.254"];
    let given = |rule: &str| {
        let found = led(&grant_of(rule), &mixed).unwrap();
        let mut found: Vec<String> = found.iter().map(IpAddr::to_string).collect();
        found.sort_unstable();
        found
    };
    assert_eq!(given("connect name.example:443"), ["192.0.2.7"]);
    let private = "connect_private name.example:443";
    assert_eq!(given(private), ["10.0.0.7", "192.0.2.7"]);
    let one = format!("{private}\nconnect 127.0.0.1:443");
    assert_eq!(given(&one), ["10.0.0.7", "127.0.0.1", "192.0.2.7"]);
}

/// The same for the names that the system answers for, which most programs
/// look up: by themselves, and to connect.
#[cfg(target_os = "linux")]
#[test]
fn a_name_the_system_answers_for_leads_where_its_rule_says() {
    use giong::net::{lookup_host, TcpStream};

    let hosts = format!(
        "{} db.internal\n169.254.169.254 meta.internal\n64:ff9b::a09:807 six.internal\n",
        inside::ADDRESS
    );
    if !inside::inside(
        "a_name_the_system_answers_for_leads_where_its_rule_says",
        &hosts,
    ) {
        return;
    }
    let listener = std::net::TcpListener::bind((inside::ADDRESS, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let ways = |grant: &Grant, to: &str| -> [Option<String>; 2] {
        under(grant, async {
            let found = lookup_host(to).await.err();
            let stream = TcpStream::connect(to).await.err();
            [found, stream].map(|e| {
                e.map(|e| {
                    assert_eq!(error::code(&e), Some(Code::GrantDenied), "{e}");
                    e.to_string()
                })
            })
        })
    };
    let db = format!("db.internal:{port}");
    for e in ways(&grant_of(&format!("connect {db}")), &db) {
        let e = e.expect("the name led into a private network");
        let why = "connect to db.internal: it leads to 10.9.8.7, an address of a private network";
        assert!(e.contains(why), "{e}");
        assert!(e.contains(&format!("`connect_private {db}`")), "{e}");
    }
    let private = grant_of(&format!("connect_private {db}"));
    assert_eq!(ways(&private, &db), [None, None]);
    // In a network that has IPv6 alone.
    let six = format!("six.internal:{port}");
    for e in ways(&grant_of(&format!("connect {six}")), &six) {
        let e = e.expect("the name led into a private network");
        assert!(e.contains(&format!("`connect_private {six}`")), "{e}");
    }
    for rule in ["connect", "connect_private"] {
        let meta = format!("meta.internal:{port}");
        for e in ways(&grant_of(&format!("{rule} {meta}")), &meta) {
            let e = e.expect("the name led to the metadata service");
            assert!(e.contains("forged request") && !e.contains('`'), "{e}");
        }
    }
}

/// A learning run writes the rule that a name needs for where it led.
#[cfg(feature = "unstable-grants")]
#[cfg(target_os = "linux")]
#[test]
fn a_learning_run_says_which_names_led_into_a_private_network() {
    use giong::net::{lookup_host, TcpStream};

    let hosts = format!(
        "{0} db.internal\n192.0.2.7 public.internal\n{0} both.internal\n192.0.2.7 both.internal\n\
         169.254.169.254 meta.internal\n",
        inside::ADDRESS
    );
    if !inside::inside(
        "a_learning_run_says_which_names_led_into_a_private_network",
        &hosts,
    ) {
        return;
    }
    std::env::set_var("GIONG_EFFECTS_LEARN", "/learned");
    let nothing = Grant::builder("service").build().unwrap();
    let service = giong::Builder::new().sandbox(giong::sandbox::Sandbox::best_effort());
    let work = async {
        // Nobody listens there.
        let e = TcpStream::connect("db.internal:5432").await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionRefused, "{e}");
        for name in ["public.internal:1", "both.internal:2", "meta.internal:80"] {
            lookup_host(name).await.unwrap();
        }
    };
    service.effects(nothing).block_on(work).unwrap();
    let text = std::fs::read_to_string("/learned").unwrap();
    let mut lines: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            "connect 169.254.169.254:80",
            "connect meta.internal:80",
            "connect public.internal:1",
            "connect_private both.internal:2",
            "connect_private db.internal:5432",
        ],
        "{text}"
    );
    grant_of(&text);
}

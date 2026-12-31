//! The text form of rules: one a line, the name of the builder's method and
//! its arguments.
//!
//! ```text
//! text    = { line (LF | CRLF) } [ line ]
//! line    = [ blank ] [ rule ] [ blank ] [ "#" comment ]
//! rule    = "connect" blank target
//!         | "connect_private" blank name ":" port
//!         | "connect_unix" blank path
//!         | "listen" blank ip ":" ( "0" | port )
//!         | "files" blank path blank ( "read-only" | "read-write" )
//!         | "run" blank path
//! blank   = ( space | tab )+, not wider than 16 columns before a word (a tab is 8)
//! path    = bare | '"' { quoted } '"'
//! bare    = visible ASCII, but not  "  #  \
//! quoted  = bare character | space | "#" | \\ | \" | \xNN
//! ```
//!
//! A manifest is reviewed by people, and what they see has to be what is
//! granted. So whatever this does not know is an error, never skipped and
//! never guessed at; a path has one spelling; and all but visible ASCII is
//! written as the bytes it is.
//!
//! giong-cli reads the same form with a reader of its own. What both have to
//! take, and what neither may, is in `tests/manifests/`.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use super::chain::{Access, Secret};
use super::net::{self, wrong, Method, Wrong};

/// What is between the words of a line.
const BLANK: [char; 2] = [' ', '\t'];

/// How wide the space before a word may be, in columns: enough to put words
/// under each other, and not to push one out of what an editor shows of a
/// line, where a reviewer does not see it.
const WIDEST: usize = 16;

/// How much of what somebody wrote a message shows, in characters.
const SHOWN: usize = 200;

/// A rule as it was given to the builder. What it names is checked when the
/// grant is built.
pub(crate) enum Rule {
    Connect(String),
    ConnectPrivate(String),
    ConnectUnix(PathBuf),
    Listen(String),
    Files(PathBuf, Access),
    Run(PathBuf),
    /// Not in a text: that would have to hold the secret.
    #[cfg_attr(not(feature = "unstable-grants"), allow(dead_code))]
    Secret(Secret, String),
}

impl Rule {
    /// The rule as a line of the text form.
    pub(crate) fn text(&self) -> String {
        match self {
            Rule::Connect(to) => format!("connect {}", escaped(&cut(to))),
            Rule::ConnectPrivate(to) => format!("connect_private {}", escaped(&cut(to))),
            Rule::ConnectUnix(path) => format!("connect_unix {}", word(path)),
            Rule::Listen(on) => format!("listen {}", escaped(&cut(on))),
            Rule::Files(dir, access) => files(dir, *access),
            Rule::Run(program) => format!("run {}", word(program)),
            Rule::Secret(secret, to) => {
                format!("secret {} to {}", shown(secret.name()), shown(to))
            }
        }
    }

    /// The rule is one that a text can have: its line is read as itself.
    #[cfg(test)]
    pub(super) fn reads_back(&self) -> bool {
        let text = self.text();
        let read = |(_, rule): (&str, Result<Option<Rule>, Wrong>)| rule.ok().flatten();
        read(read_line(&text, false)).is_some_and(|rule| rule.text() == text)
    }

    /// The same rule for another path.
    pub(super) fn with(&self, path: PathBuf) -> Option<Rule> {
        match self {
            Rule::ConnectUnix(_) => Some(Rule::ConnectUnix(path)),
            Rule::Files(_, access) => Some(Rule::Files(path, *access)),
            Rule::Run(_) => Some(Rule::Run(path)),
            _ => None,
        }
    }

    /// The path in the rule has the one spelling that a path has (see
    /// [`fault`]).
    pub(crate) fn spelled(&self) -> Result<(), Wrong> {
        let path = match self {
            Rule::ConnectUnix(path) | Rule::Files(path, _) | Rule::Run(path) => path,
            _ => return Ok(()),
        };
        if let (Rule::Run(_), Some(name)) = (self, bare(path)) {
            return Err(super::paths::looked_up(name));
        }
        let Some(why) = fault(path) else {
            return Ok(());
        };
        // Without empty names, `.` and a slash at the end.
        let up = |c: Component<'_>| c == Component::ParentDir;
        let tidy: PathBuf = path.components().collect();
        let better = fault(&tidy).is_none().then(|| self.with(tidy)).flatten();
        let fix = match better {
            Some(rule) => format!("write `{}`", rule.text()),
            None if path.components().any(up) => {
                "write the path it leads to, without the `..`".to_owned()
            }
            None => "write the whole path, from the root of the file system: a rule has no `~` \
                     and no variables, and holds wherever the service is started"
                .to_owned(),
        };
        wrong(why, fix)
    }
}

/// The name that `path` is, if it is one without a directory: `wc`.
fn bare(path: &Path) -> Option<&OsStr> {
    let mut parts = path.components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(name)), None) if name == path.as_os_str() => Some(name),
        _ => None,
    }
}

/// `files` with its arguments.
pub(crate) fn files(dir: &Path, access: Access) -> String {
    let access = match access {
        Access::ReadOnly => "read-only",
        Access::ReadWrite => "read-write",
    };
    format!("files {} {access}", word(dir))
}

/// What is against `path` in a rule, where it has one spelling: absolute, with
/// no empty name, no `.`, no `..`, and no slash at its end.
fn fault(path: &Path) -> Option<&'static str> {
    let bytes = path.as_os_str().as_encoded_bytes();
    // `C:` and the like, on Windows.
    let prefix = match path.components().next() {
        Some(Component::Prefix(prefix)) => prefix.as_os_str().len(),
        _ => 0,
    };
    let slash = |b: &u8| std::path::is_separator(char::from(*b));
    let names = match bytes[prefix..].split_first() {
        Some((first, names)) if slash(first) && path.is_absolute() => names,
        _ if bytes.is_empty() => return Some("the path is empty"),
        _ => return Some("the path is not absolute"),
    };
    let has = |name: &[u8]| names.split(slash).any(|n| n == name);
    if bytes.contains(&0) {
        Some("the path has a NUL byte in it")
    } else if cfg!(windows) && path.to_str().is_none() {
        Some("the path is not Unicode")
    } else if names.is_empty() {
        None
    } else if names.last().is_some_and(slash) {
        Some("the path ends with a slash, as one joined with an empty name does")
    } else if has(b"") {
        Some("the path has an empty name in it")
    } else if has(b".") {
        Some("the path has a `.` in it")
    } else if has(b"..") {
        Some("the path has a `..` in it")
    } else {
        None
    }
}

// ----------------------------------------------------------------- writing

/// A character that stands for itself, in quotes or not: visible ASCII but
/// for three.
fn is_plain(c: char) -> bool {
    c.is_ascii_graphic() && !matches!(c, '"' | '#' | '\\')
}

/// `path` as a word of a line.
pub(crate) fn word(path: &Path) -> String {
    let bytes = path.as_os_str().as_encoded_bytes();
    let mut out = String::with_capacity(bytes.len() + 2);
    let mut plain = !bytes.is_empty();
    for &b in bytes {
        let c = char::from(b);
        plain &= is_plain(c);
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            ' '..='~' => out.push(c),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    match plain {
        true => out,
        false => format!("\"{out}\""),
    }
}

/// `text` for a message: a line of it, at most so long, where every character
/// can be seen.
pub(crate) fn shown(text: &str) -> String {
    let (start, more) = start(text);
    escaped(start) + more
}

/// [`shown`], [`quoted`]: a name that somebody may have chosen.
pub(crate) fn shown_name(name: &str) -> String {
    let (start, more) = start(name);
    escaped(&quoted(start)) + more
}

/// [`shown_name`], a word in backticks: for a sentence that begins with it or
/// reads on after it.
pub(crate) fn ticked(name: &str) -> String {
    match shown_name(name) {
        quoted if quoted.starts_with('"') => quoted,
        word => format!("`{word}`"),
    }
}

/// So much of `text` as a message has room for, and what stands for the rest.
fn start(text: &str) -> (&str, &'static str) {
    match text.char_indices().nth(SHOWN) {
        Some((end, _)) => (&text[..end], "..."),
        None => (text, ""),
    }
}

/// `name` apart from the sentence that it stands in: a word of visible ASCII
/// as it is, and all else in double quotes, with a backslash before a quote or
/// a backslash in it, as a line of a text has a path. What is refused somebody
/// may have sent, in words that would read as the reason and the advice.
pub(crate) fn quoted(name: &str) -> Cow<'_, str> {
    let of_a_word = |c: char| match c {
        '"' | '`' => false,
        '\\' => cfg!(windows),
        c => c.is_ascii_graphic(),
    };
    if !name.is_empty() && name.chars().all(of_a_word) {
        return Cow::Borrowed(name);
    }
    let mut out = String::with_capacity(name.len() + 2);
    out.push('"');
    for c in name.chars() {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    Cow::Owned(out)
}

/// `text` in one line where every character can be seen. What is escaped
/// already stays as it is.
pub(crate) fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' | '\'' | '\\' => out.push(c),
            c if hides(c) && !c.is_ascii() => out.extend(c.escape_unicode()),
            c => out.extend(c.escape_debug()),
        }
    }
    out
}

/// How much of one name, address, path or label a message and the journal
/// have, in bytes: every host's name in full. What is refused is often what
/// somebody sent, at whatever length.
pub(crate) const LONGEST: usize = 1024;

/// `text`, or the start of it, and how long it was.
pub(crate) fn cut(text: &str) -> Cow<'_, str> {
    cut_as(text, |text| Cow::Borrowed(text))
}

/// [`cut`], [`quoted`]: a name for a message.
pub(crate) fn cut_name(name: &str) -> Cow<'_, str> {
    cut_as(name, quoted)
}

/// `path` for a message, [`cut_name`].
pub(crate) fn named(path: &Path) -> String {
    cut_name(&path.to_string_lossy()).into_owned()
}

fn cut_as(text: &str, says: fn(&str) -> Cow<'_, str>) -> Cow<'_, str> {
    if text.len() <= LONGEST {
        return says(text);
    }
    let mut end = LONGEST;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Cow::Owned(format!("{}... ({} bytes)", says(&text[..end]), text.len()))
}

// ----------------------------------------------------------------- reading

/// A character that no line may have, in a comment neither: a control
/// character but the tab, or one that changes the order in which a line is
/// shown, or breaks it for some editors.
pub(crate) fn hides(c: char) -> bool {
    match c {
        '\t' => false,
        // Bidirectional marks, embeddings, overrides and isolates, and the
        // line and paragraph separators.
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {
            true
        }
        c => c.is_control(),
    }
}

/// A rule for the builder, and where it was read.
pub(crate) struct Given {
    /// The number of the line, from 1 on, and what it says; `None` for a rule
    /// given in code.
    pub(crate) line: Option<(usize, String)>,
    pub(crate) rule: Result<Rule, Wrong>,
}

/// Reads a text, line by line.
pub(crate) fn read(text: &str) -> impl Iterator<Item = Given> + '_ {
    let last = text.matches('\n').count();
    text.split('\n').enumerate().filter_map(move |(i, line)| {
        // A line ends with LF or CRLF. The last has no end.
        let line = match line.strip_suffix('\r') {
            Some(line) if i != last => line,
            _ => line,
        };
        let (said, rule) = read_line(line, true);
        let line = Some((i + 1, shown(said.trim_matches(BLANK))));
        rule.transpose().map(|rule| Given { line, rule })
    })
}

/// What a line says, without its comment, and the rule it is, if any. With
/// `offers`, an error says what to write in its place: not while such a line
/// is tried itself, so that no error leads to the next.
fn read_line(line: &str, offers: bool) -> (&str, Result<Option<Rule>, Wrong>) {
    if line.starts_with('\u{feff}') {
        let why = "it starts with a byte order mark";
        return (line, wrong(why, "save the text as UTF-8 without one"));
    }
    if let Some(c) = line.chars().find(|&c| hides(c)) {
        let bytes = c.to_string();
        let bytes: String = bytes.bytes().map(|b| format!("\\x{b:02x}")).collect();
        let e = wrong(
            format!(
                "it has the character U+{:04X} in it, which is not seen or changes how the line \
                 looks",
                u32::from(c)
            ),
            format!("take it out; in a path it is written {bytes}, in quotes"),
        );
        return (line, e);
    }
    let (words, said) = match words(line, offers) {
        Ok(read) => read,
        Err(e) => return (line, Err(e)),
    };
    match words.split_first() {
        None => (said, Ok(None)),
        Some((method, args)) => (
            said,
            read_rule(Said { text: said, offers }, method, args).map(Some),
        ),
    }
}

/// The words of a line, quotes and all, and the line without its comment.
fn words(line: &str, offers: bool) -> Result<(Vec<&str>, &str), Wrong> {
    let mut words = Vec::new();
    let mut rest = line;
    loop {
        let before = rest;
        rest = rest.trim_start_matches(BLANK);
        if rest.is_empty() || rest.starts_with('#') {
            return Ok((words, &line[..line.len() - rest.len()]));
        }
        let blank = before[..before.len() - rest.len()].chars();
        let wide: usize = blank.map(|c| if c == '\t' { 8 } else { 1 }).sum();
        if wide > WIDEST {
            return Err(far_away(line, before, rest, wide, offers));
        }
        let end = match rest.strip_prefix('"') {
            None => rest.find(BLANK).unwrap_or(rest.len()),
            Some(quoted) => match closing(quoted) {
                Some(end) => end + 2,
                None => {
                    let line = Said { text: line, offers };
                    return wrong("a quote is not closed", or_generic(line.repaired()));
                }
            },
        };
        let (word, after) = rest.split_at(end);
        if word.starts_with('"') && !(after.is_empty() || after.starts_with(BLANK)) {
            return wrong(
                "a closing quote is not followed by a space",
                "put the whole path in quotes, with `\\\"` for a quote in it",
            );
        }
        words.push(word);
        rest = after;
    }
}

/// The error of the word that starts `rest`, which is so many columns `wide`
/// away from the one before it: `before` is the end of `line` after that.
fn far_away(line: &str, before: &str, rest: &str, wide: usize, offers: bool) -> Wrong {
    let near = format!("{} {rest}", &line[..line.len() - before.len()]);
    let word = rest.split(BLANK).next().unwrap_or_default();
    let fix = match offers.then(|| read_line(&near, false)) {
        Some((said, Ok(Some(_)))) => format!("write `{}`", said.trim_matches(BLANK)),
        _ => "write one space before it".to_owned(),
    };
    Wrong {
        why: format!(
            "`{}` is {wide} columns away from what is before it, where it is easily missed (at \
             most {WIDEST}; a tab is 8)",
            shown(word)
        )
        .into(),
        fix: fix.into(),
    }
}

/// Where the quote that ends `quoted` is.
fn closing(quoted: &str) -> Option<usize> {
    let mut escaped = false;
    quoted.bytes().position(|b| {
        let ends = b == b'"' && !escaped;
        escaped = b == b'\\' && !escaped;
        ends
    })
}

/// What a line says, and whether to offer another (see [`read_line`]).
#[derive(Clone, Copy)]
struct Said<'a> {
    text: &'a str,
    offers: bool,
}

/// The rule of the words `method` and `args`, which `said` is made of.
fn read_rule(said: Said<'_>, method: &str, args: &[&str]) -> Result<Rule, Wrong> {
    let rule = match method {
        "connect" => Rule::Connect(target(Method::Connect, args)?),
        "connect_private" => Rule::ConnectPrivate(target(Method::ConnectPrivate, args)?),
        "listen" => Rule::Listen(target(Method::Listen, args)?),
        "connect_unix" => match args {
            [path] => Rule::ConnectUnix(read_path(said, path)?),
            _ => return Err(path_words(said, args)),
        },
        "run" => match args {
            [path] => Rule::Run(read_path(said, path)?),
            [path, _, ..] => {
                let first = said.or(&format!("run {path}")).repaired();
                let all = said
                    .repaired()
                    .map(|all| format!("; if the space is in the path, {all}"));
                return wrong(
                    "a rule for a program cannot limit its arguments, and a space ends the path",
                    match first {
                        Some(first) => format!("write {first}{}", all.unwrap_or_default()),
                        None => or_generic(None),
                    },
                );
            }
            [] => return Err(path_words(said, args)),
        },
        "files" => match args {
            [path, access] => {
                let access = match *access {
                    "read-only" => Access::ReadOnly,
                    "read-write" => Access::ReadWrite,
                    other => {
                        let with = |access| said.or(&format!("files {path} {access}")).repaired();
                        return wrong(
                            format!("`{}` is no access", shown(other)),
                            match (with("read-only"), with("read-write")) {
                                (Some(read), Some(write)) => format!("write {read} or {write}"),
                                _ => "write read-only or read-write after the path".to_owned(),
                            },
                        );
                    }
                };
                Rule::Files(read_path(said, path)?, access)
            }
            _ => return Err(path_words(said, args)),
        },
        _ => return Err(no_rule(said, method, args)),
    };
    rule.spelled()?;
    Ok(rule)
}

/// The one argument of a rule that names a host or an address. That is never
/// quoted, and whoever reads it knows every character it may have.
fn target(method: Method, args: &[&str]) -> Result<String, Wrong> {
    let read = |t: &str| match method {
        Method::Listen => net::listen(t).map(drop),
        _ => net::connect(method, t).map(drop),
    };
    match args {
        [] => read("").map(|()| String::new()),
        [t] if t.starts_with('"') => wrong(
            "only a path is written in quotes",
            "write the host and the port without them",
        ),
        [t] => read(t).map(|()| (*t).to_owned()),
        [t, more, ..] => wrong(
            format!("`{}` is a word too many", shown(more)),
            match read(t) {
                Ok(()) => format!("write one rule a line, with one host and port: `{} {t}`", {
                    match method {
                        Method::Listen => "listen",
                        Method::ConnectPrivate => "connect_private",
                        _ => "connect",
                    }
                }),
                Err(_) => "write one rule a line, with one host and port".to_owned(),
            },
        ),
    }
}

/// The error of a rule for a path with too few or too many words.
fn path_words(said: Said<'_>, args: &[&str]) -> Wrong {
    let why = match args.len() {
        0 => "it names no path",
        1 => "it does not say read-only or read-write",
        _ => "a space ends the path",
    };
    let fix = or_generic(said.repaired());
    Wrong {
        why: why.into(),
        fix: fix.into(),
    }
}

fn or_generic(repaired: Option<String>) -> String {
    match repaired {
        Some(rule) => format!("write {rule}"),
        None => "write the path from the root of the file system, in quotes if it has a space in \
                 it"
        .to_owned(),
    }
}

/// The error of a line that starts with `method`, which is no rule.
fn no_rule(said: Said<'_>, method: &str, args: &[&str]) -> Wrong {
    let (why, fix) = match (method, args) {
        ("unix", _) => (
            "the rule for a Unix socket is `connect_unix`".to_owned(),
            or_generic(
                said.or(&said.text.replacen("unix", "connect_unix", 1))
                    .repaired(),
            ),
        ),
        ("connect_net", [net, port @ ..]) => {
            let port = match port {
                ["port", port] => port,
                ["any", "port"] => "*",
                _ => "443",
            };
            let net = match net.contains(':') {
                true => format!("[{net}]"),
                false => (*net).to_owned(),
            };
            let to = format!("{net}:{port}");
            let fix = match net::connect(Method::Connect, &to) {
                Ok(_) => format!("write `connect {to}`"),
                Err(e) => e.fix.into_owned(),
            };
            ("a range goes into a `connect` rule".to_owned(), fix)
        }
        ("label", _) => (
            "the label is not in the text: whoever writes that would choose the name under which \
             its refusals are logged"
                .to_owned(),
            "leave the line out, and give the label to `Grant::builder`".to_owned(),
        ),
        ("audit", _) => (
            "audit mode is not in the text: whoever writes that could switch refusing off"
                .to_owned(),
            "leave the line out, and call `GrantBuilder::audit` where the grant is built"
                .to_owned(),
        ),
        ("secret", _) => (
            "a text does not hold a secret".to_owned(),
            "leave the line out, and add the secret with `GrantBuilder::secret` where the grant \
             is built (giong's feature `unstable-grants`)"
                .to_owned(),
        ),
        _ => (
            format!("`{}` is no rule that this version knows", shown(method)),
            "start the line with connect, connect_private, connect_unix, listen, files or run, in \
             lower case and without quotes"
                .to_owned(),
        ),
    };
    Wrong {
        why: why.into(),
        fix: fix.into(),
    }
}

/// The path that `word` is, an argument of the rule `said`.
fn read_path(said: Said<'_>, word: &str) -> Result<PathBuf, Wrong> {
    let bytes = match word.strip_prefix('"') {
        Some(quoted) => unquoted(quoted.strip_suffix('"').unwrap_or(quoted)),
        None => match word.chars().find(|&c| !is_plain(c)) {
            Some(c) if c.is_ascii() => Err(format!("a path with `{c}` in it needs quotes")),
            Some(c) => Err(not_ascii(c)),
            None => Ok(word.as_bytes().to_vec()),
        },
    };
    let path = bytes.and_then(|b| to_path(b).ok_or_else(|| "the path is not Unicode".to_owned()));
    path.or_else(|why| wrong(why, or_generic(said.repaired())))
}

fn not_ascii(c: char) -> String {
    format!("`{}` in the path is not ASCII", shown(&c.to_string()))
}

/// The bytes that `quoted`, what is between two quotes, stands for.
fn unquoted(quoted: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(quoted.len());
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(c @ ('"' | '\\')) => out.push(c as u8),
                Some('x') => {
                    let digits = chars.as_str().get(..2).unwrap_or_default();
                    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
                    if digits.len() != 2 || !digits.bytes().all(hex) {
                        return Err("`\\x` is not followed by two digits, 0 to 9 and a to f".into());
                    }
                    chars = chars.as_str()[2..].chars();
                    let b = u8::from_str_radix(digits, 16).expect("two hexadecimal digits");
                    match b {
                        0 => return Err("no path has a NUL byte, `\\x00`, in it".into()),
                        b' '..=b'~' => {
                            let c = char::from(b);
                            return Err(format!("`\\x{digits}` is `{c}`, which is not written so"));
                        }
                        b => out.push(b),
                    }
                }
                _ => return Err("`\\` is not followed by `\\`, `\"` or `x`".into()),
            },
            ' ' | '#' => out.push(c as u8),
            '\t' => return Err("a tab in quotes is written `\\x09`".into()),
            c if is_plain(c) => out.push(c as u8),
            c => return Err(not_ascii(c)),
        }
    }
    Ok(out)
}

#[cfg(unix)]
fn to_path(bytes: Vec<u8>) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Some(std::ffi::OsString::from_vec(bytes).into())
}

#[cfg(not(unix))]
fn to_path(bytes: Vec<u8>) -> Option<PathBuf> {
    String::from_utf8(bytes).ok().map(PathBuf::from)
}

impl Said<'_> {
    /// Another line in the place of this one.
    fn or<'b>(&self, text: &'b str) -> Said<'b> {
        let offers = self.offers;
        Said { text, offers }
    }

    /// The rule that this line, a wrong one for a path, was probably meant to
    /// be: all between its first word and the access is the path. For a
    /// message, and only if it can be read.
    fn repaired(&self) -> Option<String> {
        if !self.offers {
            return None;
        }
        let line = self.text.trim_matches(BLANK);
        let (method, rest) = line.split_once(BLANK)?;
        let rest = rest.trim_matches(BLANK);
        let (path, access) = match (method, rest.rsplit_once(BLANK)) {
            ("files", Some((path, access @ ("read-only" | "read-write")))) => {
                (path.trim_end_matches(BLANK), format!(" {access}"))
            }
            ("files", _) => (rest, " read-only".to_owned()),
            _ => (rest, String::new()),
        };
        let bytes = match path.strip_prefix('"') {
            Some(quoted) => meant(quoted.strip_suffix('"').unwrap_or(quoted))?,
            None => path.as_bytes().to_vec(),
        };
        let line = format!("{method} {}{access}", word(&to_path(bytes)?));
        let reads = matches!(read_line(&line, false), (_, Ok(Some(_))));
        reads.then(|| format!("`{line}`"))
    }
}

/// As [`unquoted`], of what somebody wrote who does not know its rules.
fn meant(quoted: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(quoted.len());
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next()? {
                c @ ('"' | '\\') => out.push(c as u8),
                'x' => {
                    let digits = chars.as_str().get(..2)?;
                    chars = chars.as_str()[2..].chars();
                    out.push(u8::from_str_radix(digits, 16).ok()?);
                }
                _ => return None,
            },
            c => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    Some(out)
}

/// For the fuzz target in `fuzz/` (`--cfg fuzzing`).
#[cfg(fuzzing)]
pub(crate) mod fuzzing {
    use super::*;

    /// Reads the rules of a grant: each with the number of its line, as
    /// `Grant::rules` writes it; or the number of the first line that is no
    /// rule. Must never panic, and what is written has to be read as it was.
    pub fn grant_rules(text: &str) -> Result<Vec<(usize, String)>, usize> {
        let write = |rule: &Rule| {
            let to = |method: Method, to: &str| {
                let (host, port) = net::connect(method, to).expect("it was read");
                net::written(&host, port)
            };
            match rule {
                Rule::Connect(host) => format!("connect {}", to(Method::Connect, host)),
                Rule::ConnectPrivate(host) => {
                    format!("connect_private {}", to(Method::ConnectPrivate, host))
                }
                rule => rule.text(),
            }
        };
        let mut rules = Vec::new();
        let mut wrong = None;
        for Given { line, rule } in read(text) {
            let (number, said) = line.expect("it is of a text");
            assert!(!said.contains(hides));
            match rule {
                Ok(rule) => {
                    let line = write(&rule);
                    assert!(line.bytes().all(|b| matches!(b, b' '..=b'~')), "{line:?}");
                    let (_, again) = read_line(&line, false);
                    let again = again.expect("it is written right").expect("a rule");
                    assert_eq!(write(&again), line);
                    rules.push((number, line));
                }
                Err(Wrong { why, fix }) => {
                    assert!(!why.contains(hides) && !fix.contains(hides));
                    wrong = wrong.or(Some(number));
                }
            }
        }
        wrong.map_or(Ok(rules), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Numbers that look random, and are the same in every run.
    struct Random(u64);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            ((self.0 >> 11) % n as u64) as usize
        }

        fn of<'a, T: ?Sized>(&mut self, from: &[&'a T]) -> &'a T {
            from[self.below(from.len())]
        }
    }

    /// The one rule of `line`.
    fn one(line: &str) -> Result<Rule, Wrong> {
        let mut rules = read(line);
        let first = rules.next().expect("a rule");
        assert!(rules.next().is_none(), "{line:?}");
        first.rule
    }

    fn same(a: &Rule, b: &Rule) -> bool {
        match (a, b) {
            (Rule::Connect(a), Rule::Connect(b)) => a == b,
            (Rule::ConnectPrivate(a), Rule::ConnectPrivate(b)) => a == b,
            (Rule::Listen(a), Rule::Listen(b)) => a == b,
            // Not as paths, which are equal where their text is not.
            (Rule::ConnectUnix(a), Rule::ConnectUnix(b)) => a.as_os_str() == b.as_os_str(),
            (Rule::Files(a, x), Rule::Files(b, y)) => a.as_os_str() == b.as_os_str() && x == y,
            (Rule::Run(a), Rule::Run(b)) => a == b,
            _ => false,
        }
    }

    /// A path with one spelling, of names out of all that is hard to write.
    #[cfg(unix)]
    fn random_path(random: &mut Random) -> PathBuf {
        let hard: [&[u8]; 26] = [
            b" ",
            b"  ",
            b"#",
            b" #",
            b"\"",
            b"\\",
            b"\\x41",
            b"\\\"",
            b"\n",
            b"\r",
            b"\r\n",
            b"\t",
            b"\x7f",
            b"\xff",
            b"\xc3",
            b"read-only",
            b" read-write",
            b"files",
            b"x",
            b"~",
            b"$HOME",
            "\u{e9}".as_bytes(),
            "\u{202e}".as_bytes(),
            "\u{2028}".as_bytes(),
            "\u{feff}".as_bytes(),
            "\u{1d4b3}".as_bytes(),
        ];
        let mut path = Vec::new();
        for _ in 0..1 + random.below(4) {
            let mut name: Vec<u8> = Vec::new();
            for _ in 0..1 + random.below(5) {
                match random.below(3) {
                    0 => name.push(1 + random.below(255) as u8),
                    _ => name.extend(random.of(&hard)),
                }
            }
            name.retain(|b| *b != b'/');
            if !matches!(&name[..], b"" | b"." | b"..") {
                path.push(b'/');
                path.extend(name);
            }
        }
        if path.is_empty() {
            path.push(b'/');
        }
        to_path(path).unwrap()
    }

    /// Every rule reads back as itself, alone and among others.
    #[cfg(unix)]
    #[test]
    fn what_is_written_is_read_as_it_was() {
        let random = &mut Random(0x9e37_79b9_7f4a_7c15);
        let mut text = String::new();
        let mut rules = Vec::new();
        for i in 0..50_000 {
            let path = random_path(random);
            let rule = match random.below(4) {
                0 => Rule::ConnectUnix(path),
                1 => Rule::Files(path, Access::ReadOnly),
                2 => Rule::Files(path, Access::ReadWrite),
                _ => Rule::Run(path),
            };
            let line = rule.text();
            // What a person sees of it is what it is.
            assert!(line.bytes().all(|b| matches!(b, b' '..=b'~')), "{line:?}");
            let again = one(&line).unwrap_or_else(|e| panic!("{line:?}: {e:?}"));
            assert!(same(&rule, &again), "{line:?}");
            assert!(rule.reads_back(), "{line:?}");
            text += &line;
            text += random.of(&["\n", "\r\n", " # why\n", "\t#\r\n", "\n\n", "\n  "]);
            rules.push(rule);
            if i % 1000 == 999 {
                let read: Vec<Given> = read(&text).collect();
                assert_eq!(read.len(), rules.len());
                for (given, rule) in read.iter().zip(&rules) {
                    assert!(same(given.rule.as_ref().unwrap(), rule));
                }
                text.clear();
                rules.clear();
            }
        }
    }

    /// Whatever the text: it is read, line by line, without a panic, and what
    /// is taken is what is written of it.
    #[test]
    fn what_is_read_is_written_as_it_was() {
        let parts = [
            "\"",
            "\\",
            "\\x",
            "\\x0a",
            "\\x41",
            "\\x00",
            "\\\"",
            "\\\\",
            "0a",
            "a",
            "#",
            " ",
            " ",
            "\t",
            "\r",
            "\n",
            "\r\n",
            "/",
            "/a",
            "/srv/a b",
            ".",
            "..",
            "~",
            "$HOME",
            "\u{e9}",
            "\u{202e}",
            "\u{feff}",
            "\u{2028}",
            "\0",
            "files ",
            "files ",
            "run ",
            "connect ",
            "connect_private ",
            "connect_unix ",
            "unix ",
            "listen ",
            "secret ",
            "connect_net ",
            " read-only",
            " read-write",
            "read-only",
            "a.example:443",
            "10.0.0.0/8:1",
            "[::1]:0",
            "127.0.0.1:0",
            "*",
            "any port",
            "label ",
            "audit",
        ];
        let lines = [
            "connect a.example:443\n",
            "connect_private db.internal:*\r\n",
            "listen [::1]:0\n",
            "connect 10.0.0.0/8:1 # \u{e9}\n",
            "connect_unix /run/app.sock\n",
            "run /usr/bin/git\n",
            "files /srv read-only\n",
            "\tfiles \"/srv/a b\\x0a\\\\\" read-write\n",
            "\n",
            "run \"/srv/a\\\"b #\"\n",
        ];
        let random = &mut Random(7);
        let (mut taken, mut refused) = (0, 0);
        for _ in 0..200_000 {
            let mut text: String = match random.below(2) {
                0 => (0..random.below(9)).map(|_| random.of(&parts)).collect(),
                _ => (0..1 + random.below(3))
                    .map(|_| random.of(&lines))
                    .collect(),
            };
            // And something put into it, or taken out.
            for _ in 0..random.below(3) {
                let ends = text.char_indices().map(|(i, _)| i).collect::<Vec<_>>();
                let Some(&at) = ends.get(random.below(ends.len().max(1))) else {
                    break;
                };
                match random.below(2) {
                    0 => text.insert_str(at, random.of(&parts)),
                    _ => drop(text.remove(at)),
                }
            }
            let count = text.matches('\n').count() + 1;
            for Given { line, rule } in read(&text) {
                let (number, said) = line.unwrap();
                assert!((1..=count).contains(&number), "{text:?}");
                assert!(!said.contains(hides), "{said:?}");
                match rule {
                    Ok(rule) => {
                        taken += 1;
                        let line = rule.text();
                        assert!(line.bytes().all(|b| matches!(b, b' '..=b'~')), "{line:?}");
                        assert!(same(&one(&line).unwrap(), &rule), "{text:?}: {line:?}");
                        assert!(rule.reads_back(), "{line:?}");
                    }
                    Err(e) => {
                        refused += 1;
                        assert!(!e.why.is_empty() && !e.fix.ends_with(' '), "{text:?}");
                        let said = format!("{} {}", e.why, e.fix);
                        assert!(!said.contains(hides), "{text:?}: {said:?}");
                        assert!(offered(&e.fix) != Some(false), "{text:?}: {}", e.fix);
                    }
                }
            }
        }
        assert!(taken > 5_000 && refused > 50_000, "{taken} {refused}");
    }

    /// Whether every rule in `fix`, a line in backticks, can be read; `None`
    /// without one.
    fn offered(fix: &str) -> Option<bool> {
        // A path may have a backtick in it: from the first word on.
        let methods = [
            "connect ",
            "connect_private ",
            "connect_unix ",
            "listen ",
            "files ",
            "run ",
        ];
        let starts = fix.match_indices('`').map(|(i, _)| i);
        let starts = starts.filter(|i| methods.iter().any(|m| fix[i + 1..].starts_with(m)));
        let reads = |i: usize| {
            let rest = &fix[i + 1..];
            let mut ends = rest.match_indices('`').map(|(end, _)| end);
            ends.any(|end| matches!(read_line(&rest[..end], false), (_, Ok(Some(_)))))
        };
        starts.map(reads).reduce(|a, b| a && b)
    }

    /// Each of the 256 bytes, in quotes and without.
    #[cfg(unix)]
    #[test]
    fn every_byte_has_one_spelling() {
        for b in 0..=255u8 {
            let path = to_path(vec![b'/', b, b'a']).unwrap();
            let hex = format!("run \"/\\x{b:02x}a\"");
            if b == 0 {
                assert!(one(&hex).is_err() && Rule::Run(path).spelled().is_err());
                continue;
            }
            if b == b'/' {
                continue;
            }
            let rule = Rule::Run(path);
            let line = rule.text();
            assert!(same(&one(&line).unwrap(), &rule), "{line}");
            let seen = matches!(b, b' '..=b'~');
            assert_eq!(one(&hex).is_ok(), !seen, "{hex}");
            assert!(seen || line == hex, "{line}");
            let upper = format!("run \"/\\x{b:02X}a\"");
            assert!(upper == hex || one(&upper).is_err(), "{upper}");
        }
    }

    #[test]
    fn lines_that_are_no_rule() {
        for line in [
            "Connect a.example:443",
            "CONNECT a.example:443",
            "\"run\" /bin/true",
            "run",
            "run\t",
            "run bin/true",
            "run git",
            "run ~/bin/x",
            "run $HOME/x",
            "run /bin/sh -c",
            "run /a\\ b",
            "run                 /a",
            "run\t \t/a",
            "run \"/a",
            "run \"/a\"b",
            "run \"/a\"#",
            "run \"/a\\\"",
            "run /a\"b\"",
            "run \"\"",
            "run /opt/c#/bin/tool",
            "run /opt/a#",
            "run \"/bin/\\x73h\"",
            "run \"/a\\x0A\"",
            "run \"/a\\x0\"",
            "run \"/a\\n\"",
            "run \"/a\tb\"",
            "run \"/a\\x00\"",
            "run /a/",
            "run //a",
            "run /a//b",
            "run /a/./b",
            "run /a/../b",
            "run /..",
            "run /.",
            "run '/a'",
            "files",
            "files /a",
            "files /a read",
            "files /a read-only read-write",
            "files /a Read-Only",
            "files /a \"read-only\"",
            "files read-only",
            "files read-only /a",
            "files /a b read-only",
            "files /srv/\u{e9} read-only",
            "files \"/srv/\u{e9}\" read-only",
            "files /srv/docs\u{3164}read-only read-write",
            "files /srv/\u{430} read-only",
            "connect",
            "connect a.example:443 b.example:443",
            "connect \"a.example:443\"",
            "connect_private 10.0.0.7:1",
            "connect_unix app.sock",
            "connect_unix \"\\0name\"",
            "connect_unix @name",
            "listen :80",
            "unix /run/app.sock",
            "connect_net 10.0.0.0/8 port 1",
            "secret KEY to a.example:443",
            "label web",
            "audit",
            "deny /etc",
            "- run /bin/true",
            "# \u{202e}",
            "#\u{2067}",
            "\u{feff}",
            "\u{feff}run /bin/true",
            "\u{a0}run /bin/true",
            "run\u{a0}/bin/true",
            "run\u{b}/bin/true",
            "run /bin/true\r",
            "\r",
            "\0",
            "# \0",
            "# \x1b[2K",
        ] {
            assert!(one(line).is_err(), "{line:?}");
        }
        for (line, rules) in [
            ("", 0),
            (" \t ", 0),
            ("#", 0),
            ("  # t\u{e0}i li\u{1ec7}u \u{5d0} \"", 0),
            ("run /a # b", 1),
            ("run /a\t#b", 1),
            ("run \"/a\" #", 1),
            ("\trun\t\t/a ", 1),
            (
                "                run                /a                  # b",
                1,
            ),
            ("run /a\r\n", 1),
            ("run /a\r\n\r\nrun /b", 2),
        ] {
            // A path has a drive on Windows, where a slash does as well.
            let line = if cfg!(windows) {
                &line.replace('/', "C:/")
            } else {
                line
            };
            let read: Vec<Given> = read(line).collect();
            assert_eq!(read.len(), rules, "{line:?}");
            assert!(read.iter().all(|g| g.rule.is_ok()), "{line:?}");
        }
    }

    /// A path of the code is held to the one spelling too: that of a joined
    /// name that is empty is the directory of everybody.
    #[test]
    fn a_path_has_one_spelling() {
        let base = Path::new(if cfg!(windows) {
            r"C:\srv\tenants"
        } else {
            "/srv/tenants"
        });
        for (name, ok) in [
            ("a", true),
            ("a b", true),
            ("...", true),
            (".a", true),
            ("", false),
            (".", false),
            ("..", false),
            ("../..", false),
            ("a/", false),
            ("a//b", false),
            ("./a", false),
            ("a/.", false),
            ("a/../b", false),
            ("a\0b", false),
        ] {
            let path = base.join(name);
            assert_eq!(fault(&path).is_none(), ok, "{path:?}");
            let rule = Rule::Files(path, Access::ReadOnly);
            if let Err(e) = rule.spelled() {
                assert!(offered(&e.fix) != Some(false), "{}", e.fix);
            }
        }
        for path in ["", "a", "./a", "~/a"] {
            assert!(fault(Path::new(path)).is_some(), "{path:?}");
        }
        assert!(fault(Path::new(if cfg!(windows) { r"C:\" } else { "/" })).is_none());
    }

    /// `<NN>` in the files of the corpus is the byte `NN`.
    fn unescaped(text: &str) -> Vec<u8> {
        let mut parts = text.split('<');
        let mut out = parts.next().unwrap().as_bytes().to_vec();
        for part in parts {
            let (byte, rest) = part.split_once('>').expect(text);
            out.push(u8::from_str_radix(byte, 16).expect(text));
            out.extend(rest.as_bytes());
        }
        out
    }

    /// What a rule means, as the corpus says it.
    fn meaning(rule: &Rule) -> String {
        let port = |port: Option<u16>| match port {
            Some(port) => format!("port {port}"),
            None => "any port".to_owned(),
        };
        let host = |method: Method, to: &str| {
            let (host, to) = net::connect(method, to).unwrap();
            let host = match host {
                net::Host::Name(name) => format!("host {name}"),
                net::Host::Beneath(suffix) => format!("beneath {}", &suffix[1..]),
                net::Host::Net(ip, len) => format!("net {ip} prefix {len}"),
            };
            format!("{host} {}", port(to))
        };
        let path = |path: &Path| -> String {
            let bytes = path.as_os_str().as_encoded_bytes().iter();
            let plain = |b: u8| b.is_ascii_alphanumeric() || b"/._-".contains(&b);
            let one = |b: &u8| match plain(*b) {
                true => char::from(*b).to_string(),
                false => format!("<{b:02x}>"),
            };
            bytes.map(one).collect()
        };
        match rule {
            Rule::Connect(to) => format!("connect {}", host(Method::Connect, to)),
            Rule::ConnectPrivate(to) => {
                format!("connect_private {}", host(Method::ConnectPrivate, to))
            }
            Rule::ConnectUnix(at) => format!("connect_unix {}", path(at)),
            Rule::Listen(on) => {
                let (ip, on) = net::listen(on).unwrap();
                format!("listen {ip} port {on}")
            }
            Rule::Files(dir, Access::ReadOnly) => format!("files read-only {}", path(dir)),
            Rule::Files(dir, _) => format!("files read-write {}", path(dir)),
            Rule::Run(program) => format!("run {}", path(Path::new(program))),
            Rule::Secret(..) => unreachable!(),
        }
    }

    /// The manifests that giong-cli reads too mean what is written beside them,
    /// and so does what is written of them.
    #[cfg(unix)]
    #[test]
    fn the_shared_manifests_mean_the_same_to_every_reader() {
        let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/manifests");
        if !corpus.is_dir() {
            // The kernel jobs run the built test in a VM without the sources.
            return;
        }
        let mut files = 0;
        for entry in std::fs::read_dir(corpus).unwrap() {
            let file = entry.unwrap().path();
            if file.extension() != Some("rules".as_ref()) {
                continue;
            }
            files += 1;
            let text = std::fs::read_to_string(&file).unwrap();
            let want = std::fs::read_to_string(file.with_extension("meaning")).unwrap();
            let mut said = String::new();
            for Given { line, rule } in read(&text) {
                let (line, _) = line.unwrap();
                let rule = rule.unwrap_or_else(|e| panic!("{file:?}, line {line}: {e:?}"));
                assert_eq!(meaning(&one(&rule.text()).unwrap()), meaning(&rule));
                said += &format!("{line} {}\n", meaning(&rule));
            }
            assert_eq!(said, want, "{file:?}");
        }
        assert!(files >= 5, "{files}");
    }

    #[cfg(unix)]
    #[test]
    fn the_shared_mistakes_are_refused_by_every_reader() {
        let all = include_str!("../../tests/manifests/refused.txt");
        let mut texts = 0;
        for wrong in all.lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let (line, text) = wrong.split_once(' ').unwrap();
            let text = String::from_utf8(unescaped(text)).unwrap();
            let first = read(&text).find(|given| given.rule.is_err());
            let first = first.unwrap_or_else(|| panic!("{wrong:?} is taken"));
            assert_eq!(first.line.unwrap().0.to_string(), line, "{wrong:?}");
            texts += 1;
        }
        assert!(texts > 300, "{texts}");
    }

    #[test]
    fn what_a_message_shows_can_be_seen() {
        assert_eq!(shown("a \"b\" \\ '\u{e9}'"), "a \"b\" \\ '\u{e9}'");
        assert_eq!(shown("a\u{202e}b\n\0"), "a\\u{202e}b\\n\\0");
        assert_eq!(
            escaped(&shown("\u{1b}[2J\u{202e}\\")),
            "\\u{1b}[2J\\u{202e}\\"
        );
        let long = shown(&"a\n".repeat(1000));
        assert!(
            long.chars().count() < 2 * SHOWN && long.ends_with("..."),
            "{long}"
        );
    }

    /// Unquoted it is one word. In quotes it ends where the quotes do.
    #[test]
    fn a_name_in_a_message_ends_where_it_ends() {
        for word in ["/srv/a.b:80", "[::1]:80", "it's", "*.example.com", "a#b"] {
            assert_eq!(quoted(word), word);
            assert_eq!(ticked(word), format!("`{word}`"));
        }
        for (name, said) in [
            ("", r#""""#),
            ("a b", r#""a b""#),
            ("a\u{a0}b", "\"a\u{a0}b\""),
            ("caf\u{e9}", "\"caf\u{e9}\""),
            ("a`b", r#""a`b""#),
            (r#"a". Fix: "#, r#""a\". Fix: ""#),
            (r#"a \". Fix: "#, r#""a \\\". Fix: ""#),
        ] {
            assert_eq!(quoted(name), said);
            assert_eq!(ticked(name), escaped(said));
        }
        assert_eq!(quoted(r"a\b") == r"a\b", cfg!(windows));
        // Also where it is cut: what stands for the rest is not in it.
        let long = "\"".repeat(LONGEST + 1);
        let said = format!("\"{}\"... (1025 bytes)", "\\\"".repeat(LONGEST));
        assert_eq!(cut_name(&long), said);
        let said = format!("\"{}\"...", "\\\"".repeat(SHOWN));
        assert_eq!(shown_name(&long), said);
        // A line break in it is seen too.
        assert_eq!(shown_name("a\nb"), "\"a\\nb\"");
    }

    #[test]
    fn every_byte_that_is_plain() {
        // Which characters are written as they are depends on no version of
        // the tables of Unicode.
        let plain = (0..=0x10ffff)
            .filter_map(char::from_u32)
            .filter(|&c| is_plain(c));
        assert_eq!(plain.count(), 91);
    }
}

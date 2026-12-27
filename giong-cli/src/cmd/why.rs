//! Why nothing serves, in the words of whoever said it: the compiler's text
//! for a build that failed, and the code, the message and the fix of the giong
//! error a service ended with. `giong dev` puts them into `failure`, so that
//! `giong dev status`, `giong dev wait` and the MCP tools answer with the
//! cause, and nobody runs a second command to learn it.

use giong_json::{json, Value};

use crate::build::{is_of_the_machine, FETCH};
use crate::buildbox;
use crate::code::Code;
use crate::pages::PAGES;
use crate::report::{Finding, Severity};

/// How many errors of a failed build come with the compiler's text.
const SHOWN: usize = 3;
/// How much of that text is kept, in bytes: an agent reads every byte of an
/// answer, and one error in a generic type can fill a screen.
const TEXT: usize = 4096;
/// How many of the errors after those are named, by place and title.
const NAMED: usize = 5;
/// How many calls that the sandbox refused are shown of the first program, and
/// how much of each, in characters: all, unless it tried to hide some.
const CALLS: usize = 45;
const CALL: usize = 1000;
/// The longest line that names one, in characters.
const NAMED_LINE: usize = 160;
/// The longest line of a text that is cut, in bytes: the linker's command
/// alone can fill it, and what the linker found wrong comes after it.
const LINE: usize = 400;
/// Room for the line that says how much of an error was left out.
const NOTE: usize = 64;
/// The longest title of an error, and message of a giong error in a
/// finding's title, in characters.
pub(crate) const MESSAGE: usize = 300;

/// The one finding that says why a build failed (how many errors, then the
/// compiler's own text of the first ones), and the place, code and title of
/// those errors one by one, for `failure.errors`: their text is in the finding
/// already, which an agent gets twice (`findings` and `failure`).
///
/// What the build sandbox refused says why by itself, with its own way out,
/// and errors of the compiler may only come from it: then it is that one. The
/// first says what to do (what no build needs comes first,
/// `Build::refused`), and of the others so much is shown that one sees what
/// they are.
pub(crate) fn build_failure(findings: &[Finding]) -> (Finding, Vec<Value>) {
    let of_sandbox = [Code::BUILD_REFUSED, Code::BUILD_SANDBOX];
    let refused: Vec<&Finding> = findings
        .iter()
        .filter(|f| of_sandbox.contains(&f.code))
        .collect();
    if let Some((first, others)) = refused.split_first() {
        let mut why = (*first).clone();
        why.detail = calls(&first.detail, CALLS, CALL);
        for f in others.iter().take(SHOWN - 1) {
            why.detail.push_str(&format!(
                "\n\n{}\n{}",
                f.title,
                calls(&f.detail, NAMED, MESSAGE)
            ));
        }
        let rest = others.get(SHOWN - 1..).unwrap_or_default();
        why.detail.push_str(&in_a_line_each(rest, ""));
        why.detail = why.detail.trim_start().to_string();
        let shown = refused.iter().take(SHOWN).map(|f| in_short(f)).collect();
        return (why, shown);
    }
    let errors: Vec<&Finding> = findings
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .collect();
    let picked = pick(&errors);
    let whole: Vec<String> = picked.iter().map(|i| compiler_text(errors[*i])).collect();
    let sizes: Vec<usize> = whole.iter().map(String::len).collect();
    let texts: Vec<String> = whole
        .iter()
        .zip(shares(&sizes, TEXT))
        .zip(&picked)
        .map(|((text, share), i)| cut(text, share, shown_by(errors[*i])))
        .collect();
    let shown = picked.iter().map(|i| in_short(errors[*i])).collect();
    let mut detail = texts.join("\n\n");
    let others: Vec<&Finding> = errors
        .iter()
        .enumerate()
        .filter(|(i, _)| !picked.contains(i))
        .map(|(_, e)| *e)
        .collect();
    detail.push_str(&in_a_line_each(&others, " (giong check shows them all)"));
    let finding = Finding::new(
        Code::BUILD_FAILED,
        Severity::Error,
        format!(
            "the build failed ({} {})",
            errors.len(),
            if errors.len() == 1 { "error" } else { "errors" }
        ),
    )
    .detail(detail)
    // What no change of the code mends.
    .fix(
        match (errors.iter()).find(|e| e.fix == FETCH || is_of_the_machine(&e.fix)) {
            Some(e) => format!(
                "{}; then giong dev restart, or giong dev where it has ended",
                e.fix
            ),
            None => "fix the code and save: giong dev builds and starts it again".to_string(),
        },
    );
    // The first error's place, where giong check gives one.
    let finding = match errors.iter().find_map(|f| f.place.as_ref()) {
        Some(p) => finding.at(p.file.clone(), p.line, p.column),
        None => finding,
    };
    (finding, shown)
}

/// Whether [`build_failure`] shows all of a refusal that is its first.
pub(crate) fn shows_all(refusal: &Finding) -> bool {
    let detail = &refusal.detail;
    detail.lines().count() <= CALLS && detail.lines().all(|l| l.chars().count() <= CALL)
}

/// `most` of the refused calls in `detail`, one a `line` of so many
/// characters. The program chose their
/// order: some of each kind (connecting, reading) come before more of one, so
/// that a crowd of small ones does not hide what it was after.
pub(crate) fn calls(detail: &str, most: usize, line: usize) -> String {
    let lines: Vec<&str> = detail.lines().collect();
    // By how many of its kind came before it.
    let mut order: Vec<(usize, usize)> = (0..lines.len())
        .map(|i| {
            let alike = lines[..i]
                .iter()
                .filter(|l| buildbox::kind(l) == buildbox::kind(lines[i]));
            (alike.count(), i)
        })
        .collect();
    order.sort_unstable();
    order.truncate(most);
    order.sort_unstable_by_key(|(_, i)| *i);
    let mut shown: Vec<String> = order.iter().map(|(_, i)| clip(lines[*i], line)).collect();
    if lines.len() > most {
        shown.push(format!(
            "  ... and {} more, which giong dev has printed (in the background to \
             .giong/runner.log)",
            lines.len() - most
        ));
    }
    shown.join("\n")
}

/// The errors that are not shown in full, for the end of a detail, and `how`
/// to see more of them.
fn in_a_line_each(others: &[&Finding], how: &str) -> String {
    if others.is_empty() {
        return String::new();
    }
    let mut text = format!(
        "\n\n{} more {}{how}:",
        others.len(),
        if others.len() == 1 { "error" } else { "errors" }
    );
    for e in others.iter().take(NAMED) {
        text.push_str(&format!("\n{}", clip(&named(e), NAMED_LINE)));
    }
    if others.len() > NAMED {
        text.push_str("\n...");
    }
    text
}

/// The place, code and title of an error.
fn in_short(e: &Finding) -> Value {
    json!({
        "code": compiler_code(e),
        "title": clip(&e.title, MESSAGE),
        "file": e.place.as_ref().map(|p| p.file.clone()),
        "line": e.place.as_ref().map(|p| p.line),
        "column": e.place.as_ref().map(|p| p.column),
    })
}

/// Which errors to show in full: the first of each title, then the next ones
/// whatever their title. One mistake can give the same error at sixteen
/// places, and three of those would hide the other mistakes.
fn pick(errors: &[&Finding]) -> Vec<usize> {
    let mut picked: Vec<usize> = Vec::new();
    for any in [false, true] {
        for (i, e) in errors.iter().enumerate() {
            let new = !picked.iter().any(|p| errors[*p].title == e.title);
            if picked.len() < SHOWN && !picked.contains(&i) && (new || any) {
                picked.push(i);
            }
        }
    }
    crate::order::sort(&mut picked);
    picked
}

/// What the compiler printed for an error, without colours.
fn compiler_text(e: &Finding) -> String {
    let text = e.detail.trim_end();
    if text.is_empty() {
        named(e)
    } else {
        text.to_string()
    }
}

/// The command that shows the whole text of an error: `giong check` links
/// nothing, so it finds nothing wrong in a build that failed there.
fn shown_by(e: &Finding) -> &'static str {
    if e.title.starts_with("linking with ") {
        "cargo build"
    } else {
        "giong check"
    }
}

/// `src/lib.rs:49:18: mismatched types [E0308]`.
fn named(e: &Finding) -> String {
    match &e.place {
        Some(p) => format!("{}:{}:{}: {}", p.file, p.line, p.column, e.title),
        None => e.title.clone(),
    }
}

/// The compiler's code of an error (`E0308`, or the name of a denied lint),
/// which its title ends with; giong's own for one that is not the compiler's
/// (cargo that could not read a manifest); none for a syntax error.
fn compiler_code(e: &Finding) -> Option<String> {
    if e.code != Code::BUILD_FAILED {
        return Some(e.code.to_string());
    }
    let (_, code) = e.title.strip_suffix(']')?.rsplit_once(" [")?;
    Some(code.to_string())
}

/// How many bytes each text may keep so that all of them fit in `limit`: a
/// short one stays whole, and the long ones share what is left evenly.
fn shares(sizes: &[usize], limit: usize) -> Vec<usize> {
    let mut shortest_first: Vec<usize> = (0..sizes.len()).collect();
    crate::order::sort_by_key(&mut shortest_first, |i| sizes[*i]);
    let mut shares = vec![0; sizes.len()];
    let mut left = limit;
    for (done, i) in shortest_first.iter().enumerate() {
        shares[*i] = sizes[*i].min(left / (sizes.len() - done));
        left -= shares[*i];
    }
    shares
}

/// `text` within `limit` bytes: its long lines cut short, then cut after a
/// line, with a note that says how much was left out and which command
/// (`shown_by`) shows it.
fn cut(text: &str, limit: usize, shown_by: &str) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let room = limit.saturating_sub(NOTE);
    let mut out = String::new();
    let mut left = text.lines();
    let mut more = 0;
    for line in left.by_ref() {
        let mut end = line.len().min(LINE);
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        let dots = if end < line.len() { "..." } else { "" };
        if out.len() + end + dots.len() + 1 > room {
            more = 1;
            break;
        }
        out.push_str(&line[..end]);
        out.push_str(dots);
        out.push('\n');
    }
    more += left.count();
    out + &match more {
        0 => format!("... (long lines cut: {shown_by} shows them)"),
        1 => format!("... (1 more line: {shown_by} shows it)"),
        n => format!("... ({n} more lines: {shown_by} shows them)"),
    }
}

/// `text` on one line, cut to `max` characters.
pub(crate) fn clip(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > max {
        line.chars().take(max).collect::<String>() + "..."
    } else {
        line
    }
}

/// An error of giong as it was printed: its code, its message, and its fix
/// when the text gives one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Coded {
    number: u16,
    /// On one line, for a title.
    pub(crate) message: String,
    fix: Option<String>,
}

impl Coded {
    pub(crate) fn code(&self) -> Code {
        Code::of(self.number).unwrap_or_else(|| Code::runtime(self.number, ""))
    }

    /// The file of `migrations/` the message is about, and the line when it
    /// says one (`migrations/0002_add_age.sql:3 failed: ...`): the page of
    /// `GIONG-E5044` promises both.
    pub(crate) fn place(&self) -> Option<(String, u32)> {
        let word = self
            .message
            .split_whitespace()
            .find(|w| w.starts_with("migrations/"))?;
        let end = word.find(".sql")? + ".sql".len();
        let line = word[end..].strip_prefix(':').and_then(|l| l.parse().ok());
        Some((word[..end].to_string(), line.unwrap_or(1)))
    }

    /// What to do about it: the error's own words, or else the first advice
    /// of its page (the one `giong explain` prints).
    pub(crate) fn fix(&self) -> String {
        if self.code() == Code::MIGRATION_FAILED {
            // The page also speaks of the commands to run without giong dev.
            return format!(
                "correct the SQL and save: giong dev starts the service again, which applies the \
                 file (giong explain {} says more)",
                self.code()
            );
        }
        let mut fix = self
            .fix
            .clone()
            .or_else(|| page_fix(self.number))
            .unwrap_or_else(|| "fix the code".to_string());
        if !fix.ends_with(['.', '?', '!']) {
            fix.push('.');
        }
        format!(
            "{fix} giong dev starts the service again at the next save (giong explain {} says more)",
            self.code()
        )
    }
}

/// The giong error that ended a service, when the last thing it said is one.
/// `lines` are its last ones, `program` its name, `code` its exit status, and
/// `panic` the message of its panic.
///
/// Only what ended it: a coded warning printed long before, a request's log
/// line with a code, or whatever was said last by a service that was killed is
/// not the reason, and a wrong reason is worse than none.
pub(crate) fn ended_with(
    lines: &[String],
    program: &str,
    code: Option<i32>,
    panic: Option<&str>,
) -> Option<Coded> {
    match code {
        // A panic ends a process with status 101, or with a signal when it
        // aborts.
        None | Some(101) => coded(panic?, program),
        // What `main` gives when it fails. A crash on Windows is a status
        // too, outside this range.
        Some(1..=255) => {
            let (message, line) = last_words(lines, program)?;
            coded(&message, program).or_else(|| coded(line, program))
        }
        Some(_) => None,
    }
}

/// What a service that failed as it started said last, without its name
/// (`shop: API_KEY is not set`, `Error: "no config"`): the title of a failed
/// start says it on one line ([`clip`]), since "stopped with status 1" sends a
/// reader looking. Only for a status that `main` gives, and only a message
/// that is the service's own: anything else may be about something else.
pub(crate) fn said_as_it_failed(
    lines: &[String],
    program: &str,
    code: Option<i32>,
) -> Option<String> {
    if !matches!(code, Some(1..=255)) {
        return None;
    }
    let (message, _) = last_words(lines, program)?;
    let own = message
        .strip_prefix(program)
        .and_then(|rest| rest.strip_prefix(": "))
        .or_else(|| message.strip_prefix("Error: "))?;
    let own = own
        .strip_prefix('"')
        .and_then(|o| o.strip_suffix('"'))
        .unwrap_or(own);
    Some(own.trim_end_matches('.').to_string()).filter(|m| !m.trim().is_empty())
}

/// The environment variable that `text` says is missing or wrong, and whether
/// it is missing: `API_KEY is not set`, `WORKERS="two" is not a number`,
/// `API_KEY: NotPresent` (what `expect("API_KEY")` prints for one that is not
/// there). A name has an underscore, or an `=` after it, or such words that
/// end what its line says of it: neither `POST` in a message is a variable,
/// nor the `JSON` that is missing a field, nor the `TLS` that is not set up.
pub(crate) fn variable_named(text: &str) -> Option<(String, bool)> {
    const MISSING: [&str; 7] = [
        " is not set",
        " must be set",
        " should be set",
        " not set",
        " is missing",
        ": NotPresent",
        ": environment variable not found",
    ];
    let name = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_';
    let mut rest = text;
    while let Some(at) = rest.find(|c: char| c.is_ascii_uppercase()) {
        let part_of_a_word = rest[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let from = &rest[at..];
        let end = from.find(|c| !name(c)).unwrap_or(from.len());
        let (word, after) = from.split_at(end);
        rest = after;
        if part_of_a_word || word.len() < 3 {
            continue;
        }
        let quotes = ['`', '\'', '"'];
        let unquoted = after.trim_start_matches(quotes);
        let missing = MISSING.iter().find_map(|m| unquoted.strip_prefix(m));
        let goes_on = |rest: &str| {
            let next = rest.trim_start_matches(|c| c == ' ' || quotes.contains(&c));
            next.starts_with(char::is_alphanumeric)
        };
        if missing.is_some_and(|rest| word.contains('_') || !goes_on(rest)) {
            return Some((word.to_string(), true));
        }
        let wrong = after.starts_with('=')
            || (word.contains('_')
                && (unquoted.starts_with(" must ") || unquoted.starts_with(" is not ")));
        if wrong {
            return Some((word.to_string(), false));
        }
    }
    None
}

/// The last message of a service that ended, and its last line. The message
/// is the last line that starts with the program's name and those that follow
/// it, since one can span lines (the SQL of a migration that failed), or only
/// the last line when another library's message follows, or none starts so.
/// Log lines (JSON) do not count.
fn last_words<'a>(lines: &'a [String], program: &str) -> Option<(String, &'a str)> {
    let plain: Vec<&'a str> = lines
        .iter()
        .map(|l| l.trim_end())
        .filter(|l| !l.is_empty() && !l.starts_with('{'))
        .collect();
    let own = |l: &str| {
        l.strip_prefix(program)
            .is_some_and(|rest| rest.starts_with(": "))
            || l.starts_with("Error: ")
    };
    let last = plain.last()?;
    let mut start = plain
        .iter()
        .rposition(|l| own(l))
        .unwrap_or(plain.len() - 1);
    if plain[start + 1..].iter().any(|l| starts_a_message(l)) {
        start = plain.len() - 1;
    }
    // anyhow has its backtrace after the causes: `giong dev` asks for one.
    let said = plain[start..]
        .iter()
        .take_while(|l| !super::dev::is_backtrace(l));
    Some((said.copied().collect::<Vec<_>>().join("\n"), last))
}

/// Whether a line starts with a name and a colon, as a message does
/// (`giong-mcp: listening on...`).
fn starts_a_message(line: &str) -> bool {
    line.split_once(": ").is_some_and(|(name, _)| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// The giong error a message is, however it was printed: with `{}`
/// (`shop: GIONG-E5043: ...`), or with `{:?}`, as `main` prints the error it
/// returns and `unwrap` the one it meets.
fn coded(text: &str, program: &str) -> Option<Coded> {
    displayed(text, program).or_else(|| debugged(text))
}

/// `<where>: GIONG-E1201: <message>. Fix: <fix>. See <page>`, the last two
/// parts only in the runtime's own errors.
fn displayed(text: &str, program: &str) -> Option<Coded> {
    const MARK: &str = "GIONG-E";
    let at = text.find(MARK)?;
    let before = &text[..at];
    // At the start of a message, not a mention of a code in one.
    if !(before.is_empty() || before.ends_with(": ")) || before.contains('\n') {
        return None;
    }
    let rest = &text[at + MARK.len()..];
    let number = rest.get(..4)?.parse().ok()?;
    let rest = rest[4..].strip_prefix(": ")?;
    let rest = rest.split(" See https://").next().unwrap_or(rest);
    let (message, fix) = match rest.split_once(" Fix: ") {
        Some((message, fix)) => (message, Some(fix.trim().to_string())),
        None => (rest, None),
    };
    // What the program was doing (`DATABASE_URL: `), without its own name.
    let doing = before.strip_prefix(program).unwrap_or(before);
    let doing = doing
        .strip_prefix(": ")
        .unwrap_or(doing)
        .trim_start_matches("Error: ");
    Some(Coded {
        number,
        message: clip(
            &format!(
                "{doing}{}",
                message
                    .trim_end()
                    // Said by a service that knows nothing of giong dev, which
                    // starts it again itself.
                    .trim_end_matches(". Fix it and start again")
                    .trim_end_matches('.')
            ),
            MESSAGE,
        ),
        fix,
    })
}

/// `Error { code: InvalidAddress, message: "...", fix: "..." }`, the
/// runtime's error with `{:?}`. The page of a code says the name it has in
/// the code.
fn debugged(text: &str) -> Option<Coded> {
    let rest = text.split_once("Error { code: ")?.1;
    let (name, rest) = rest.split_once(", message: \"")?;
    let named = format!("In code: `giong::error::Code::{name}`");
    let number = PAGES.iter().find(|(_, p)| p.contains(&named))?.0;
    let (message, rest) = unquoted(rest)?;
    let fix = rest
        .strip_prefix(", fix: \"")
        .and_then(unquoted)
        .map(|(fix, _)| fix);
    Some(Coded {
        number,
        message: clip(message.trim_end_matches('.'), MESSAGE),
        fix,
    })
}

/// A string as `{:?}` prints it, read from after its opening quote, and what
/// follows its closing one.
fn unquoted(text: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut chars = text.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some((out, &text[i + 1..])),
            '\\' => match chars.next()?.1 {
                'n' | 'r' | 't' => out.push(' '),
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    None
}

/// The first advice of an error's page, as plain text.
fn page_fix(number: u16) -> Option<String> {
    let page = PAGES.iter().find(|(n, _)| *n == number)?.1;
    let advice = page.split_once("## How to fix it\n")?.1.trim_start();
    let first = advice.lines().next()?;
    let first = first.strip_prefix("- ").unwrap_or(first);
    Some(without_links(first))
}

/// `[text](url)` as `text`: a link into the docs leads nowhere in a terminal.
fn without_links(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, link)) = rest.split_once('[') {
        let parts = link
            .split_once("](")
            .and_then(|(name, after)| Some((name, after.split_once(')')?.1)));
        out.push_str(before);
        match parts {
            Some((name, after)) if !name.contains('[') => {
                out.push_str(name);
                rest = after;
            }
            _ => {
                out.push('[');
                rest = link;
            }
        }
    }
    out + rest
}

/// `lines` with a panic that repeats an earlier one, message, place and
/// backtrace, cut to one line: every worker runs the same start-up code, so a
/// service that panics there prints it once for each.
pub(crate) fn each_panic_once(lines: &[String]) -> Vec<String> {
    let place = |l: &str| {
        let at = l
            .find(" panicked at ")
            .filter(|_| l.starts_with("thread "))?;
        Some((at, l[at..].to_string()))
    };
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    // Where each panic begins, and what its first line says after the
    // thread's name.
    let mut seen: Vec<(usize, String)> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let Some((name_ends, what)) = place(&lines[i]) else {
            out.push(lines[i].clone());
            i += 1;
            continue;
        };
        let first = seen.iter().find(|(_, w)| *w == what).map(|(at, _)| *at);
        let same = first.map_or(0, |first| {
            (1..)
                .take_while(|n| {
                    first + n < i && i + n < lines.len() && lines[first + n] == lines[i + n]
                })
                .count()
        });
        if same == 0 {
            seen.push((i, what));
            out.push(lines[i].clone());
        } else {
            out.push(format!("{} panicked there too", &lines[i][..name_ends]));
        }
        i += 1 + same;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(line: u32, title: &str, text: &str) -> Finding {
        Finding::new(Code::BUILD_FAILED, Severity::Error, title)
            .detail(text)
            .at("src/lib.rs", line, 18)
    }

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(String::from).collect()
    }

    #[test]
    fn a_failed_build_is_one_finding_with_the_compilers_text() {
        let text = "error[E0308]: mismatched types\n  --> src/lib.rs:49:18\n   |\n\
                    49 |     let n: u32 = s;\n   |                  ^ expected `u32`, found `String`";
        let warning = Finding::new(Code::COMPILER_WARNING, Severity::Warning, "a warning");
        let (f, errors) =
            build_failure(&[error(49, "mismatched types [E0308]", text), warning.clone()]);
        assert_eq!(f.code, Code::BUILD_FAILED);
        assert_eq!(f.title, "the build failed (1 error)");
        assert_eq!(f.detail, text);
        let p = f.place.as_ref().expect("the first error's place");
        assert_eq!((p.file.as_str(), p.line, p.column), ("src/lib.rs", 49, 18));
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0]["code"], "E0308");
        assert_eq!(errors[0]["title"], "mismatched types [E0308]");
        assert_eq!(errors[0]["file"], "src/lib.rs");
        assert_eq!(errors[0]["line"], 49);
        assert_eq!(errors[0]["column"], 18);
        // The text is in the finding already.
        assert_eq!(errors[0]["rendered"], Value::Null);

        // Seven errors: three in full, the others by name.
        let many: Vec<Finding> = (1..=7)
            .map(|n| error(n, &format!("error {n}"), &format!("text {n}")))
            .chain([warning])
            .collect();
        let (f, errors) = build_failure(&many);
        assert_eq!(f.title, "the build failed (7 errors)");
        assert_eq!(errors.len(), 3);
        assert_eq!(errors[0]["code"], Value::Null, "a syntax error has none");
        assert_eq!(
            f.detail,
            "text 1\n\ntext 2\n\ntext 3\n\n4 more errors (giong check shows them all):\n\
             src/lib.rs:4:18: error 4\nsrc/lib.rs:5:18: error 5\nsrc/lib.rs:6:18: error 6\n\
             src/lib.rs:7:18: error 7"
        );

        // cargo that failed before it compiled anything: no place, and
        // giong's own code.
        let cargo = Finding::new(
            Code::CARGO_FAILED,
            Severity::Error,
            "error: no such dependency",
        );
        let (f, errors) = build_failure(&[cargo]);
        assert_eq!(f.detail, "error: no such dependency");
        assert!(f.place.is_none());
        assert_eq!(errors[0]["code"], "GIONG-E5002");
        assert_eq!(errors[0]["file"], Value::Null);
        assert!(f.fix.starts_with("fix the code and save"), "{}", f.fix);

        // Nothing in the code is wrong when git wants a password, nor when a
        // crate is not here that the sandbox has cargo look for.
        // Nor when a toolchain is there in part.
        let half = crate::build::of_half_a_toolchain("missing manifest in toolchain '1.99.0'");
        for what_helps in [crate::build::ASK_GIT_YOURSELF, FETCH, &half.unwrap()] {
            let title = "error: failed to get `x`";
            let git = Finding::new(Code::CARGO_FAILED, Severity::Error, title).fix(what_helps);
            let (f, _) = build_failure(&[git]);
            assert!(f.fix.starts_with(what_helps), "{}", f.fix);
            assert!(f.fix.contains("; then giong dev restart"), "{}", f.fix);
        }
    }

    /// Not "fix the code": what the sandbox refused, and what to do then.
    #[test]
    fn what_the_sandbox_refused_says_why_by_itself() {
        let refused = Finding::new(Code::BUILD_REFUSED, Severity::Error, "x asked")
            .detail("refused: reading y")
            .fix("do not");
        let (f, errors) = build_failure(&[error(1, "e [E0308]", "text"), refused.clone()]);
        assert_eq!(f, refused);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0]["code"], "GIONG-E5089");
        assert_eq!(errors[0]["title"], "x asked");

        // The one named second may be the hostile one, also when it is the
        // same crate again.
        let again = refused.clone().detail("refused: a\nb\nc\nd\ne\nf");
        let more = [refused.clone(), again, refused.clone(), refused.clone()];
        let (f, errors) = build_failure(&more);
        assert_eq!((f.title, f.fix), (refused.title, refused.fix));
        assert_eq!(
            f.detail,
            "refused: reading y\n\nx asked\nrefused: a\nb\nc\nd\ne\n  ... and 1 more, which \
             giong dev has printed (in the background to .giong/runner.log)\n\n\
             x asked\nrefused: reading y\n\n1 more error:\nx asked"
        );
        assert_eq!(errors.len(), 3);

        // Five small ones first do not hide what the program was after.
        let made: Vec<String> = (0..9).map(|i| format!("  refused: making {i}")).collect();
        let all = format!(
            "{}\n  refused: connecting to z\n  refused: reading k",
            made.join("\n")
        );
        let shown = calls(&all, NAMED, MESSAGE);
        let first: Vec<&str> = shown.lines().take(NAMED).map(str::trim).collect();
        let want = [
            "making 0",
            "making 1",
            "making 2",
            "connecting to z",
            "reading k",
        ];
        assert_eq!(first, want.map(|w| format!("refused: {w}")));
        assert!(shown.contains("... and 6 more"), "{shown}");
    }

    /// The same mistake at many places does not hide the others.
    #[test]
    fn errors_of_other_kinds_are_shown_before_repeated_ones() {
        let found: Vec<Finding> = (1..=16)
            .map(|n| error(n, "expected outer doc comment [E0753]", "doc"))
            .chain([error(
                30,
                "cannot find value `x` in this scope [E0425]",
                "x",
            )])
            .collect();
        let (_, errors) = build_failure(&found);
        let at: Vec<u64> = errors.iter().filter_map(|e| e["line"].as_u64()).collect();
        assert_eq!(at, [1, 2, 30]);
    }

    /// Every byte of a failure goes into an agent's context, most of them
    /// twice (the finding and `failure.detail`).
    #[test]
    fn the_compilers_text_is_bounded() {
        let long: String = (0..200)
            .map(|n| format!("   = note: the trait bound number {n} is not satisfied\n"))
            .collect();
        let found: Vec<Finding> = (1..=40)
            .map(|n| {
                let title = format!("the trait bound `{}` {n}", "Vec<é>, ".repeat(100));
                // The second is short: it stays whole.
                error(n, &title, if n == 2 { "short" } else { &long })
            })
            .collect();
        let (f, errors) = build_failure(&found);
        assert!(f.detail.len() <= TEXT + 1200, "{} bytes", f.detail.len());
        assert_eq!(errors.len(), 3);
        let texts: Vec<&str> = f.detail.split("\n\n").collect();
        let (first, third) = (texts[0], texts[2]);
        assert_eq!(texts[1], "short");
        assert_eq!(first, third, "the long ones share the room");
        assert!(first.len() > TEXT / 3 && first.len() <= TEXT / 2, "{first}");
        // Cut after a whole line, with how much is missing and who has it.
        let shown = first.lines().count() - 1;
        assert!(
            first.ends_with(&format!(
                "is not satisfied\n... ({} more lines: giong check shows them)",
                200 - shown
            )),
            "{first}"
        );
        assert!(f
            .detail
            .contains("37 more errors (giong check shows them all):"));
        assert!(f.detail.ends_with("\n..."), "{}", f.detail);
        // One endless line is cut too, on a character's edge, and so is a
        // title (`compile_error!` can hold any text).
        let endless = "é".repeat(9000);
        let (f, errors) = build_failure(&[error(1, &endless, &format!("x{endless}"))]);
        assert!(f.detail.len() <= TEXT, "{} bytes", f.detail.len());
        assert!(f
            .detail
            .ends_with("é...\n... (long lines cut: giong check shows them)"));
        let title = errors[0]["title"].as_str().unwrap();
        assert_eq!(title.chars().count(), MESSAGE + 3);
    }

    /// The linker's command comes before what it found wrong, and grows with
    /// the project: it does not push the reason out. `giong check` does not
    /// link, so it is not what shows the rest.
    #[test]
    fn the_linkers_reason_is_kept_after_its_long_command() {
        let title = "linking with `cc` failed: exit status: 1";
        let command = format!("  = note:  \"cc\" {}", "\"-lserde\" ".repeat(600));
        let reason = "  = note: rust-lld: error: unable to find library -lpq";
        let text = format!("error: {title}\n  |\n{command}\n{reason}");
        let (f, _) = build_failure(&[error(1, title, &text)]);
        assert!(f.detail.contains(reason), "{}", f.detail);
        assert!(f
            .detail
            .ends_with("\n... (long lines cut: cargo build shows them)"));
        let undefined = format!("{text}\n{}", "undefined symbol: x\n".repeat(400));
        let (f, _) = build_failure(&[error(1, title, &undefined)]);
        assert!(f.detail.len() <= TEXT, "{} bytes", f.detail.len());
        assert!(f.detail.ends_with(" more lines: cargo build shows them)"));
    }

    #[test]
    fn the_giong_error_a_service_ended_with_is_read_back() {
        // A service of giong new, with its own message: the fix is the first
        // advice of the code's page.
        let said = "shop: applied migrations/0001_init.sql\n\
                    {\"level\":\"info\",\"event\":\"request\"}\n\
                    shop: GIONG-E5043: migrations/0001_init.sql changed after it was applied: undo \
                    the change\n";
        let e = ended_with(&lines(said), "shop", Some(1), None).expect("a coded error");
        assert_eq!(e.code(), Code::MIGRATION_CHANGED);
        assert_eq!(
            e.message,
            "migrations/0001_init.sql changed after it was applied: undo the change"
        );
        let fix = e.fix();
        assert!(fix.starts_with("Undo the edit (`git checkout"), "{fix}");
        assert!(fix.contains("giong explain GIONG-E5043"), "{fix}");

        // One that spans lines: the SQL is in it.
        let said = "shop: GIONG-E5044: migrations/0002_notes.sql failed: near \"TABEL\": syntax \
                    error in CREATE TABEL notes (\n  id INTEGER\n);\n at offset 7. Fix it\n";
        let e = ended_with(&lines(said), "shop", Some(1), None).expect("a coded error");
        assert_eq!(e.code(), Code::MIGRATION_FAILED);
        assert!(
            e.message
                .ends_with("notes ( id INTEGER ); at offset 7. Fix it"),
            "{}",
            e.message
        );

        // The runtime's own, with its fix, after what the program was doing.
        let said = "shop: LISTEN: GIONG-E0100: \"localhost\" is a host name. Fix: write the IP \
                    address, as in \"127.0.0.1:80\". See https://github.com/x/E0100.md";
        let e = ended_with(&lines(said), "shop", Some(1), None).expect("a coded error");
        assert_eq!(e.code().to_string(), "GIONG-E0100");
        assert_eq!(e.message, "LISTEN: \"localhost\" is a host name");
        assert!(
            e.fix()
                .starts_with("write the IP address, as in \"127.0.0.1:80\". giong dev starts"),
            "{}",
            e.fix()
        );

        // What `main` prints for the error it returns, and `unwrap`.
        let shown = "Custom { kind: InvalidInput, error: Error { code: InvalidAddress, message: \
                     \"\\\"localhost\\\" is a host name\", fix: \"write the IP address\" } }";
        let returned = lines(&format!("listening soon\nError: {shown}"));
        let unwrapped = format!("called `Result::unwrap()` on an `Err` value: {shown}");
        for e in [
            ended_with(&returned, "shop", Some(1), None),
            ended_with(&[], "shop", Some(101), Some(&unwrapped)),
        ] {
            let e = e.expect("a coded error");
            assert_eq!(e.code().to_string(), "GIONG-E0100");
            assert_eq!(e.message, "\"localhost\" is a host name");
            assert!(e.fix().starts_with("write the IP address."), "{}", e.fix());
        }

        // A panic, also one that aborts (no exit status).
        let panic =
            "GIONG-E1201: invalid route pattern \"/{id\". Fix: write \"/{id}\". See https://x";
        for code in [Some(101), None] {
            let e = ended_with(&[], "shop", code, Some(panic)).expect("a coded error");
            assert_eq!(e.code().to_string(), "GIONG-E1201");
            assert_eq!(e.message, "invalid route pattern \"/{id\"");
        }
    }

    /// A wrong reason is worse than none.
    #[test]
    fn a_code_that_did_not_end_the_service_is_not_its_reason() {
        let coded = "shop: GIONG-E3202: redis does not answer; retrying in 5 s";
        for (said, code) in [
            // Said long before what ended it.
            (
                format!("{coded}\nshop: WORKERS=\"x\" is not a number"),
                Some(1),
            ),
            (format!("{coded}\nother-library: out of handles"), Some(1)),
            // Killed: what it said last did not end it.
            (coded.to_string(), None),
            // It panicked, and the panic has no code.
            (coded.to_string(), Some(101)),
            // A crash on Windows (an access violation).
            (coded.to_string(), Some(-1073741819)),
            // A request's log line, and a mention of a code.
            (
                "{\"level\":\"error\",\"error\":{\"cause\":\"x: GIONG-E3004: no\"}}".into(),
                Some(1),
            ),
            ("shop: see GIONG-E3004: it explains".into(), Some(1)),
            ("shop: GIONG-E30: no".into(), Some(1)),
            (String::new(), Some(1)),
        ] {
            let panic = (code == Some(101)).then_some("boom");
            assert_eq!(
                ended_with(&lines(&said), "shop", code, panic),
                None,
                "{said}"
            );
        }
    }

    #[test]
    fn a_failed_migration_has_its_place_and_one_thing_to_do() {
        let said = |at: &str| {
            lines(&format!(
                "shop: applied migrations/0001_init.sql\n\
                 shop: GIONG-E5044: migrations/{at} failed: near \"ALTR\": syntax error; nothing \
                 of it was applied (it ran in a transaction). Fix it and start again"
            ))
        };
        let e = ended_with(&said("0002_add_age.sql:3"), "shop", Some(1), None).unwrap();
        assert_eq!(e.place(), Some(("migrations/0002_add_age.sql".into(), 3)));
        // giong dev starts it again: the service cannot know that.
        assert!(e.message.ends_with("(it ran in a transaction)"), "{e:?}");
        assert!(e.fix().starts_with("correct the SQL and save"), "{e:?}");
        assert!(!e.fix().contains("giong db migrate"), "{}", e.fix());
        // PostgreSQL and MySQL name no line of the file.
        let e = ended_with(&said("0002_add_age.sql"), "shop", Some(1), None).unwrap();
        assert_eq!(e.place(), Some(("migrations/0002_add_age.sql".into(), 1)));
        let other = "shop: GIONG-E3002: cannot connect to 127.0.0.1:5432";
        let e = ended_with(&lines(other), "shop", Some(1), None).unwrap();
        assert_eq!(e.place(), None);
    }

    #[test]
    fn a_failed_start_is_named_by_what_the_service_said() {
        for (said, code, want) in [
            (
                "shop: API_KEY is not set",
                Some(1),
                Some("API_KEY is not set"),
            ),
            ("Error: \"no config\"", Some(1), Some("no config")),
            ("starting\nshop: no disk.", Some(2), Some("no disk")),
            // Another program's words, or none at all, may be about anything.
            ("other: out of handles", Some(1), None),
            ("listening on 127.0.0.1:8080", Some(1), None),
            ("", Some(1), None),
            // Killed, or a crash on Windows: its last words did not end it.
            ("shop: ready", None, None),
            ("shop: ready", Some(-1073741819), None),
        ] {
            let got = said_as_it_failed(&lines(said), "shop", code);
            assert_eq!(got.as_deref(), want, "{said}");
        }
    }

    #[test]
    fn a_variable_is_named_when_the_message_is_about_one() {
        for (text, want) in [
            ("API_KEY is not set", Some(("API_KEY", true))),
            ("`API_KEY` is missing", Some(("API_KEY", true))),
            ("the key: API_KEY: NotPresent", Some(("API_KEY", true))),
            // What `expect` says of it in most Rust code.
            ("API_KEY must be set: NotPresent", Some(("API_KEY", true))),
            ("`PORT` should be set", Some(("PORT", true))),
            ("WORKERS=\"two\" is not a number", Some(("WORKERS", false))),
            ("CACHE_MB must be at least 1", Some(("CACHE_MB", false))),
            ("PORT is not set, and has no default", Some(("PORT", true))),
            ("config.json: the JSON is missing the field port", None),
            ("config.json: the JSON is missing \"port\"", None),
            ("config.json: the JSON is missing `port`", None),
            ("invalid value: \"PORT is not set\"", Some(("PORT", true))),
            ("the TLS is not set up", None),
            ("POST is not allowed here", None),
            ("GET /items must be signed", None),
            ("no route for MY_KEY", None),
            ("myAPI_KEY is not set", None),
            ("the id is not set", None),
            ("", None),
        ] {
            let got = variable_named(text);
            let got = got
                .as_ref()
                .map(|(name, missing)| (name.as_str(), *missing));
            assert_eq!(got, want, "{text}");
        }
    }

    /// An error of anyhow has its causes on the lines below it, and a service
    /// can add a line of its own: neither goes on with what was said.
    #[test]
    fn a_variable_is_named_when_more_lines_follow() {
        for said in [
            "Error: PORT is not set\n\nCaused by:\n    environment variable not found",
            "Error: no address\n\nCaused by:\n    0: PORT is not set\n    1: not found",
            "shop: PORT is not set\nSee the README",
            "Error: PORT is not set\n\nStack backtrace:\n   0: anyhow::Error::msg\n             at x.rs:1:1",
        ] {
            let message = said_as_it_failed(&lines(said), "shop", Some(1)).unwrap();
            assert_eq!(
                variable_named(&message),
                Some(("PORT".into(), true)),
                "{said}"
            );
            assert!(!message.contains("anyhow"), "{message}");
        }
    }

    /// The advice taken from a page reads as a sentence in a terminal.
    #[test]
    fn every_page_has_a_first_advice() {
        for (number, _) in PAGES {
            let fix = page_fix(*number).unwrap_or_else(|| panic!("E{number:04} has none"));
            assert!(fix.len() > 10, "E{number:04}: {fix}");
            assert!(!fix.contains("]("), "E{number:04}: {fix}");
        }
        assert_eq!(
            without_links("see [the page](a.md), `x[0]` and [b](c)"),
            "see the page, `x[0]` and b"
        );
    }

    #[test]
    fn workers_that_panic_the_same_way_are_shown_once() {
        let one = |worker: u32, line: u32| {
            format!(
                "thread 'giong-{worker}' (2{worker}) panicked at src/users.rs:{line}:10:\n\
                 no such route\nstack backtrace:\n   5: shop::routes\n             at ./src/users.rs:1\n\n"
            )
        };
        let all = lines(&format!(
            "starting\n{}{}{}bye",
            one(0, 9),
            one(1, 9),
            one(2, 8)
        ));
        let want = lines(&format!(
            "starting\n{}thread 'giong-1' (21) panicked there too\n{}bye",
            one(0, 9),
            one(2, 8)
        ));
        assert_eq!(each_panic_once(&all), want);
    }
}

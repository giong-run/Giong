//! A reader of TOML, for what giong has to know of cargo's settings and of a
//! `Cargo.toml`, and cargo does not say.
//!
//! cargo reads the same files, and ends when one is not TOML. So this one is
//! no judge: after what it does not understand it goes on with the next line.

use std::collections::HashMap;

/// A value, with the line of every key in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Text(String),
    /// A number, a date, `true` or `false`, as it is written.
    Bare(String),
    Array(Vec<Item>),
    Table(Table),
}

/// In the order of the file, and the first with a key found at once: a manifest
/// may have thousands of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Table {
    entries: Vec<Entry>,
    first: HashMap<String, usize>,
}

impl Table {
    fn add(&mut self, key: &str, line: usize, item: Item) -> &mut Item {
        let at = self.entries.len();
        self.first.entry(key.to_string()).or_insert(at);
        let key = key.to_string();
        self.entries.push(Entry { key, line, item });
        &mut self.entries[at].item
    }

    fn get(&mut self, key: &str) -> Option<&mut Item> {
        let at = *self.first.get(key)?;
        Some(&mut self.entries[at].item)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub key: String,
    /// From 1.
    pub line: usize,
    pub item: Item,
}

/// How deep arrays and tables in one line of a file may be.
const DEEPEST: usize = 64;

/// The most names in one key.
const LONGEST: usize = 256;

/// Where what follows a header goes that is not understood: no table that
/// anybody knows.
const NOWHERE: &str = "\0unread";

impl Item {
    /// What is at `path`, the names of tables and the key in the last one.
    pub fn entry(&self, path: &[&str]) -> Option<&Entry> {
        let (first, rest) = path.split_first()?;
        let Item::Table(table) = self else {
            return None;
        };
        let found = &table.entries[*table.first.get(*first)?];
        if rest.is_empty() {
            return Some(found);
        }
        found.item.entry(rest)
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn at(&self, path: &[&str]) -> Option<&Item> {
        self.entry(path).map(|e| &e.item)
    }

    /// Its entries, if it is a table.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn table(&self) -> &[Entry] {
        match self {
            Item::Table(t) => &t.entries,
            _ => &[],
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn text(&self) -> Option<&str> {
        match self {
            Item::Text(t) => Some(t),
            _ => None,
        }
    }

    /// Itself, or, of an array, what is in it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn each(&self) -> &[Item] {
        match self {
            Item::Array(all) => all,
            one => std::slice::from_ref(one),
        }
    }

    /// Calls `see` with each entry in it, however deep, and the names of the
    /// tables around that.
    pub fn walk<'a>(&'a self, see: &mut dyn FnMut(&[&'a str], &'a Entry)) {
        fn go<'a>(
            item: &'a Item,
            around: &mut Vec<&'a str>,
            see: &mut dyn FnMut(&[&'a str], &'a Entry),
        ) {
            match item {
                Item::Table(t) => {
                    for e in &t.entries {
                        see(around, e);
                        around.push(&e.key);
                        go(&e.item, around, see);
                        around.pop();
                    }
                }
                Item::Array(all) => all.iter().for_each(|i| go(i, around, see)),
                Item::Text(_) | Item::Bare(_) => {}
            }
        }
        go(self, &mut Vec::new(), see);
    }
}

/// The table that `text` is.
pub fn parse(text: &str) -> Item {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut r = Reader {
        rest: text,
        line: 1,
    };
    let mut root = Table::default();
    let mut header = Vec::new();
    loop {
        r.blank(true);
        if r.rest.is_empty() {
            return Item::Table(root);
        }
        if r.statement(&mut root, &mut header).is_none() {
            while !matches!(r.next(), None | Some('\n')) {}
        }
    }
}

struct Reader<'a> {
    rest: &'a str,
    line: usize,
}

impl Reader<'_> {
    fn next(&mut self) -> Option<char> {
        let c = self.rest.chars().next()?;
        self.rest = &self.rest[c.len_utf8()..];
        self.line += usize::from(c == '\n');
        Some(c)
    }

    fn eat(&mut self, what: &str) -> bool {
        let rest = self.rest.strip_prefix(what);
        self.rest = rest.unwrap_or(self.rest);
        rest.is_some()
    }

    fn while_it(&mut self, is: impl Fn(char) -> bool) -> &str {
        let (some, rest) = self
            .rest
            .split_at(self.rest.find(|c| !is(c)).unwrap_or(self.rest.len()));
        self.rest = rest;
        some
    }

    /// Goes past spaces, and past the ends of `lines` and comments.
    fn blank(&mut self, lines: bool) {
        loop {
            self.while_it(|c| matches!(c, ' ' | '\t' | '\r'));
            if lines && self.rest.starts_with('#') {
                self.while_it(|c| c != '\n');
            }
            if !(lines && self.rest.starts_with('\n')) {
                return;
            }
            self.next();
        }
    }

    /// `[a.b]`, `[[a.b]]` or `a.b = value`.
    fn statement(&mut self, root: &mut Table, header: &mut Vec<String>) -> Option<()> {
        let line = self.line;
        if self.eat("[") {
            let one_of_many = self.eat("[");
            *header = vec![NOWHERE.into()];
            let key = self.key()?;
            if !self.eat(if one_of_many { "]]" } else { "]" }) {
                return None;
            }
            if one_of_many {
                let (last, around) = key.split_last()?;
                let table = inside(root, around, line)?;
                match table.get(last) {
                    Some(Item::Array(all)) => all.push(Item::Table(Table::default())),
                    Some(_) => return None,
                    None => {
                        let one = vec![Item::Table(Table::default())];
                        table.add(last, line, Item::Array(one));
                    }
                }
            } else {
                inside(root, &key, line)?;
            }
            *header = key;
            return Some(());
        }
        let (key, item) = self.pair(0)?;
        put(inside(root, header, line)?, &key, line, item)
    }

    fn pair(&mut self, depth: usize) -> Option<(Vec<String>, Item)> {
        let key = self.key()?;
        if !self.eat("=") {
            return None;
        }
        self.blank(false);
        Some((key, self.value(depth)?))
    }

    fn key(&mut self) -> Option<Vec<String>> {
        let mut parts = Vec::new();
        loop {
            self.blank(false);
            if self.rest.starts_with(['"', '\'']) {
                parts.push(self.string()?);
            } else {
                let bare = self.while_it(|c| c.is_alphanumeric() || c == '-' || c == '_');
                parts.push(Some(bare).filter(|b| !b.is_empty())?.to_string());
            }
            if parts.len() > LONGEST {
                return None;
            }
            self.blank(false);
            if !self.eat(".") {
                return Some(parts);
            }
        }
    }

    fn value(&mut self, depth: usize) -> Option<Item> {
        if depth > DEEPEST {
            return None;
        }
        if self.rest.starts_with(['"', '\'']) {
            return self.string().map(Item::Text);
        }
        if self.eat("[") {
            let mut all = Vec::new();
            loop {
                self.blank(true);
                if self.eat("]") {
                    return Some(Item::Array(all));
                }
                all.push(self.value(depth + 1)?);
                self.blank(true);
                if !self.eat(",") && !self.rest.starts_with(']') {
                    return None;
                }
            }
        }
        if self.eat("{") {
            let mut table = Table::default();
            loop {
                self.blank(true);
                if self.eat("}") {
                    return Some(Item::Table(table));
                }
                let line = self.line;
                let (key, item) = self.pair(depth + 1)?;
                put(&mut table, &key, line, item)?;
                self.blank(true);
                if !self.eat(",") && !self.rest.starts_with('}') {
                    return None;
                }
            }
        }
        let bare = self.while_it(|c| !matches!(c, ',' | ']' | '}' | '#' | '\n'));
        let bare = bare.trim();
        (!bare.is_empty()).then(|| Item::Bare(bare.to_string()))
    }

    /// One of the four kinds of strings.
    fn string(&mut self) -> Option<String> {
        let quote = self.next()?;
        let two = if quote == '"' { "\"\"" } else { "''" };
        let long = self.eat(two);
        if long {
            self.eat("\r");
            if self.rest.starts_with('\n') {
                self.next();
            }
        }
        let mut out = String::new();
        loop {
            match self.next()? {
                c if c == quote => {
                    if !long {
                        return Some(out);
                    }
                    if self.eat(two) {
                        // Up to two more before the three are the text's.
                        while self.rest.starts_with(quote) {
                            out.extend(self.next());
                        }
                        return Some(out);
                    }
                    out.push(c);
                }
                '\n' if !long => return None,
                '\\' if quote == '"' => out.extend(self.escaped(long)?),
                c => out.push(c),
            }
        }
    }

    /// What is after a `\`: a character, or nothing for the end of a line.
    fn escaped(&mut self, long: bool) -> Option<Option<char>> {
        let digits = match self.next()? {
            'b' => return Some(Some('\u{8}')),
            't' => return Some(Some('\t')),
            'n' => return Some(Some('\n')),
            'f' => return Some(Some('\u{c}')),
            'r' => return Some(Some('\r')),
            'e' => return Some(Some('\u{1b}')),
            c @ ('"' | '\\') => return Some(Some(c)),
            'x' => 2,
            'u' => 4,
            'U' => 8,
            ' ' | '\t' | '\r' | '\n' if long => {
                while self.rest.starts_with([' ', '\t', '\r', '\n']) {
                    self.next();
                }
                return Some(None);
            }
            _ => return None,
        };
        let code = u32::from_str_radix(self.rest.get(..digits)?, 16).ok()?;
        self.rest = &self.rest[digits..];
        char::from_u32(code).map(Some)
    }
}

/// The table at `path` in `table`, made where it is not there; of an array of
/// tables the last one. `None` when something else is there.
fn inside<'t>(table: &'t mut Table, path: &[String], line: usize) -> Option<&'t mut Table> {
    let Some((first, rest)) = path.split_first() else {
        return Some(table);
    };
    let item = match table.first.contains_key(first) {
        true => table.get(first)?,
        false => table.add(first, line, Item::Table(Table::default())),
    };
    let item = match item {
        Item::Array(all) => all.last_mut()?,
        one => one,
    };
    match item {
        Item::Table(t) => inside(t, rest, line),
        _ => None,
    }
}

fn put(table: &mut Table, key: &[String], line: usize, item: Item) -> Option<()> {
    let (last, around) = key.split_last()?;
    inside(table, around, line)?.add(last, line, item);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each value with its path and line: `a.b:3=text`.
    fn all(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        parse(text).walk(&mut |around, e| {
            let value = match &e.item {
                Item::Text(t) => format!("{t:?}"),
                Item::Bare(b) => b.clone(),
                Item::Array(all) if all.iter().all(|i| i.text().is_some()) => {
                    let all: Vec<&str> = all.iter().filter_map(Item::text).collect();
                    format!("[{}]", all.join(" "))
                }
                _ => return,
            };
            let path = [around, &[&e.key]].concat().join(".");
            out.push(format!("{path}:{}={value}", e.line));
        });
        out
    }

    #[test]
    fn it_reads_what_cargo_reads() {
        let text = "\u{feff}top = 1 # one\r\n\
                    [ a . \"b.c\" ]\n\
                    d.e = 'C:\\x' # two\n\
                    list = [ \"p#\", # three\n  'q', ]\n\
                    [[many]]\nn = 1\n[[many]]\nn = 2\n[many.sub]\nk = true\n\
                    [z]\nin = { x = \"1\", y.z = [\"2\"], # TOML 1.1\n  w = 1979-05-27 07:32:00 }\n";
        assert_eq!(
            all(text),
            [
                "top:1=1",
                "a.b.c.d.e:3=\"C:\\\\x\"",
                "a.b.c.list:4=[p# q]",
                "many.n:7=1",
                "many.n:9=2",
                "many.sub.k:11=true",
                "z.in.x:13=\"1\"",
                "z.in.y.z:13=[2]",
                "z.in.w:14=1979-05-27 07:32:00",
            ]
        );
        let read = parse(text);
        assert_eq!(read.entry(&["z", "in"]).unwrap().line, 13);
        assert_eq!(
            read.at(&["a", "b.c", "d", "e"]).unwrap().text(),
            Some("C:\\x")
        );
        assert_eq!(read.at(&["a", "b.c", "list", "p"]), None);
    }

    #[test]
    fn strings_are_what_they_say() {
        for (toml, said) in [
            (r#""""#, ""),
            ("''", ""),
            (r#""\u00e9\x41\t\"\\""#, "\u{e9}A\t\"\\"),
            (r"'\n'", r"\n"),
            ("\"\"\"\nx = 1\n[y]\n\"\"\"", "x = 1\n[y]\n"),
            ("\"\"\"a \\\n   b\"\"\"", "a b"),
            ("\"\"\"\"two\"\" \"\"\"\"\"", "\"two\"\" \"\""),
            ("'''\r\nit's'''", "it's"),
            ("\"\"\"a\\\r\n\t\u{a0}b\"\"\"", "a\u{a0}b"),
        ] {
            let read = parse(&format!("k = {toml}\nafter = 1"));
            assert_eq!(read.at(&["k"]).and_then(Item::text), Some(said), "{toml}");
            assert!(read.at(&["after"]).is_some(), "{toml}");
        }
    }

    /// Of the first of the same name, as of the only one.
    #[test]
    fn a_file_with_many_tables_is_read_at_once() {
        let many: String = (0..100_000)
            .map(|n| format!("[t.n{n}]\nk = {n}\n"))
            .collect();
        let began = std::time::Instant::now();
        let read = parse(&many);
        assert_eq!(read.entry(&["t", "n99999", "k"]).unwrap().line, 200_000);
        // Looking through all for each took minutes.
        assert!(began.elapsed() < std::time::Duration::from_secs(20));
        assert_eq!(
            parse("a = 1\na = 2").at(&["a"]),
            Some(&Item::Bare("1".into()))
        );
    }

    #[test]
    fn what_is_no_toml_costs_its_line() {
        for text in [
            "a = ",
            "a",
            "= 1",
            "a = \"x",
            "a = [1 2]",
            "[a",
            "a = \"\\q\"",
            "\"",
        ] {
            let read = parse(&format!("{text}\nb = 1\n[c]\nd = 1\n"));
            assert!(read.at(&["c", "d"]).is_some(), "{text}");
        }
        // Nor does it take what is in no table for somebody's.
        let of = |text: &str| parse(text).table().len();
        assert_eq!(of("[a\nb = 1\n"), 1);
        assert!(parse("[a\nb = 1\n").at(&["a"]).is_none());
        // An empty name is one, in quotes.
        assert_eq!(
            all("a = { \"\" = 1, b = 2 }\n[\"\"]\nb = 3"),
            ["a.:1=1", "a.b:1=2", ".b:3=3"]
        );
        let deep = format!("a = {}\nb = 1", "[".repeat(100_000));
        assert_eq!(all(&deep), ["b:2=1"]);
        let deep = format!("[{}a]\nb = 1\n[c]\nd = 1", "a.".repeat(1_000_000));
        assert_eq!(all(&deep)[1..], ["c.d:4=1"]);
    }
}

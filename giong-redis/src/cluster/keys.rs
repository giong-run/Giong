//! Which arguments of a command are keys, from the server's own `COMMAND`
//! table: the key specifications of Redis 7 and Valkey, or the first key,
//! last key and step of Redis 6.
//!
//! Reading the table from the server, rather than keeping one here, routes
//! module commands and new commands right too.

use std::collections::HashMap;

use crate::value::Value;

/// Where a command's keys are.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum KeyInfo {
    /// The command has no keys: any node can answer it.
    None,
    /// Redis 6: keys from `first` to `last` (counted from the end when
    /// negative) every `step` arguments.
    Range { first: i64, last: i64, step: i64 },
    /// Redis 7 and Valkey: key specifications.
    Specs(Box<[Spec]>),
    /// Only the server can tell (`COMMAND GETKEYS`): a command whose keys
    /// move with its arguments on a server without key specifications.
    Server,
}

/// A key specification: where the search for keys begins, and how they
/// are found from there.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Spec {
    begin: Begin,
    find: Find,
}

#[derive(Clone, Debug, PartialEq)]
enum Begin {
    /// At this argument.
    Index(i64),
    /// After this keyword, looked for from `from` (from the end when
    /// negative).
    Keyword { keyword: Box<[u8]>, from: i64 },
}

#[derive(Clone, Debug, PartialEq)]
enum Find {
    /// Keys from the beginning to `last` (counted from the end when
    /// negative, then cut to the part `limit` says) every `step`.
    Range { last: i64, step: i64, limit: i64 },
    /// The number of keys is the argument `numkeys` after the beginning;
    /// the keys start `first` after the beginning, every `step`.
    Keynum { numkeys: i64, first: i64, step: i64 },
}

/// The arguments do not fit the command's key specification (too few, a
/// key count that is not a number): the server answers them with an error,
/// whichever node gets them.
#[derive(Debug, PartialEq)]
pub(crate) struct Malformed;

/// The commands of a server, by name in capitals; a subcommand as
/// `CONFIG|GET`.
#[derive(Debug, Default)]
pub(crate) struct KeyTable {
    commands: HashMap<Box<[u8]>, Entry>,
}

#[derive(Debug)]
struct Entry {
    info: KeyInfo,
    /// Its subcommands have entries of their own (Redis 7).
    container: bool,
}

/// A string in a reply, whatever kind of string it came as.
fn text(v: &Value) -> Option<&[u8]> {
    match v {
        Value::Bulk(b) => Some(b),
        Value::Status(s) => Some(s.as_bytes()),
        Value::Verbatim { text, .. } => Some(text.as_bytes()),
        _ => None,
    }
}

fn int(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) => Some(*i),
        _ => text(v).and_then(|t| std::str::from_utf8(t).ok()?.parse().ok()),
    }
}

/// The elements of an array or a set.
fn items(v: &Value) -> &[Value] {
    match v {
        Value::Array(a) | Value::Set(a) => a,
        _ => &[],
    }
}

/// A field of a map, which RESP2 sends as a flat array of pairs.
fn field<'a>(v: &'a Value, name: &str) -> Option<&'a Value> {
    match v {
        Value::Map(pairs) => pairs
            .iter()
            .find(|(k, _)| text(k).is_some_and(|k| k.eq_ignore_ascii_case(name.as_bytes())))
            .map(|(_, v)| v),
        Value::Array(flat) => flat
            .chunks_exact(2)
            .find(|p| text(&p[0]).is_some_and(|k| k.eq_ignore_ascii_case(name.as_bytes())))
            .map(|p| &p[1]),
        _ => None,
    }
}

impl KeyTable {
    /// Reads the server's answer to `COMMAND`. Entries it cannot read are
    /// left out: their commands go to any node, and a redirection takes
    /// them to the right one.
    pub(crate) fn parse(reply: &Value) -> KeyTable {
        let mut table = KeyTable::default();
        for c in items(reply) {
            table.add(c);
        }
        table
    }

    fn add(&mut self, c: &Value) {
        let c = items(c);
        let Some(name) = c.first().and_then(text) else {
            return;
        };
        let movable = c.get(2).is_some_and(|flags| {
            items(flags)
                .iter()
                .any(|f| text(f).is_some_and(|f| f.eq_ignore_ascii_case(b"movablekeys")))
        });
        let first = c.get(3).and_then(int).unwrap_or(0);
        let last = c.get(4).and_then(int).unwrap_or(0);
        let step = c.get(5).and_then(int).unwrap_or(0);
        let specs = c
            .get(8)
            .map(|s| items(s).iter().filter_map(parse_spec).collect::<Vec<_>>());
        let subcommands = c.get(9).map(items).unwrap_or(&[]);
        let upper = name.to_ascii_uppercase();
        let info = match specs {
            // Redis 7: the key specifications say it all. Those of kinds
            // not known here (`unknown`, as for SORT's BY patterns) name
            // no key the cluster routes by.
            Some(specs) if !specs.is_empty() => KeyInfo::Specs(specs.into()),
            Some(_) => KeyInfo::None,
            // Redis 6.
            None if movable => legacy_movable(&upper),
            None if first > 0 && step > 0 => KeyInfo::Range { first, last, step },
            None => KeyInfo::None,
        };
        for sub in subcommands {
            self.add(sub);
        }
        self.commands.insert(
            upper.into(),
            Entry {
                info,
                container: !subcommands.is_empty(),
            },
        );
    }

    /// How many commands it knows, subcommands included.
    pub(crate) fn len(&self) -> usize {
        self.commands.len()
    }

    /// Where the keys of a command are, `args[0]` being its name in
    /// capitals; `None` for a command the server did not list.
    pub(crate) fn info(&self, args: &[&[u8]]) -> Option<&KeyInfo> {
        let entry = self.commands.get(*args.first()?)?;
        if entry.container {
            if let Some(sub) = args.get(1) {
                let mut name = Vec::with_capacity(args[0].len() + 1 + sub.len());
                name.extend_from_slice(args[0]);
                name.push(b'|');
                name.extend(sub.iter().map(u8::to_ascii_uppercase));
                if let Some(e) = self.commands.get(name.as_slice()) {
                    return Some(&e.info);
                }
            }
        }
        Some(&entry.info)
    }
}

/// Redis 6 lists no key specifications: for the scripting commands, whose
/// keys follow their count in the third argument, the place is known here;
/// the server finds the others.
fn legacy_movable(name: &[u8]) -> KeyInfo {
    match name {
        b"EVAL" | b"EVALSHA" | b"EVAL_RO" | b"EVALSHA_RO" | b"FCALL" | b"FCALL_RO" => {
            KeyInfo::Specs(
                vec![Spec {
                    begin: Begin::Index(2),
                    find: Find::Keynum {
                        numkeys: 0,
                        first: 1,
                        step: 1,
                    },
                }]
                .into(),
            )
        }
        _ => KeyInfo::Server,
    }
}

fn parse_spec(spec: &Value) -> Option<Spec> {
    let begin = field(spec, "begin_search")?;
    let find = field(spec, "find_keys")?;
    let bs = field(begin, "spec")?;
    let begin = match text(field(begin, "type")?)? {
        b"index" => Begin::Index(int(field(bs, "index")?)?),
        b"keyword" => Begin::Keyword {
            keyword: text(field(bs, "keyword")?)?.to_ascii_uppercase().into(),
            from: int(field(bs, "startfrom")?)?,
        },
        _ => return None,
    };
    let fs = field(find, "spec")?;
    let find = match text(field(find, "type")?)? {
        b"range" => Find::Range {
            last: int(field(fs, "lastkey")?)?,
            step: int(field(fs, "keystep")?)?,
            limit: int(field(fs, "limit")?)?,
        },
        b"keynum" => Find::Keynum {
            numkeys: int(field(fs, "keynumidx")?)?,
            first: int(field(fs, "firstkey")?)?,
            step: int(field(fs, "keystep")?)?,
        },
        _ => return None,
    };
    Some(Spec { begin, find })
}

/// Calls `f` with each key of a command, as the server finds them
/// (`getKeysUsingKeySpecs` in Redis' db.c). `info` must not be
/// [`KeyInfo::Server`].
pub(crate) fn for_each_key<'a>(
    info: &KeyInfo,
    args: &[&'a [u8]],
    mut f: impl FnMut(&'a [u8]),
) -> Result<(), Malformed> {
    let argc = args.len() as i64;
    let mut range = |first: i64, last: i64, step: i64| -> Result<(), Malformed> {
        if step <= 0 || first < 1 {
            return Err(Malformed);
        }
        let mut i = first;
        while i <= last {
            match args.get(i as usize) {
                Some(key) => f(key),
                None => return Err(Malformed),
            }
            i = i.saturating_add(step);
        }
        Ok(())
    };
    match info {
        KeyInfo::None | KeyInfo::Server => Ok(()),
        KeyInfo::Range { first, last, step } => {
            let last = if *last < 0 {
                argc.saturating_add(*last)
            } else {
                *last
            };
            range(*first, last, *step)
        }
        KeyInfo::Specs(specs) => {
            for spec in specs.iter() {
                let first = match &spec.begin {
                    Begin::Index(i) => *i,
                    Begin::Keyword { keyword, from } => {
                        let found = if *from >= 0 {
                            (*from..argc).find(|&i| eq(args, i, keyword))
                        } else {
                            (1..=argc.saturating_add(*from))
                                .rev()
                                .find(|&i| eq(args, i, keyword))
                        };
                        match found {
                            Some(i) => i.saturating_add(1),
                            // An optional keyword (STORE) that is not
                            // there: no keys from this spec.
                            None => continue,
                        }
                    }
                };
                match spec.find {
                    Find::Range { last, step, limit } => {
                        let last = if last >= 0 {
                            first.saturating_add(last)
                        } else if limit <= 1 {
                            argc.saturating_add(last)
                        } else {
                            // As Redis: a part of what follows, such as
                            // the first half for XREAD's keys and ids.
                            first
                                .saturating_add(argc.saturating_sub(first) / limit)
                                .saturating_add(last)
                        };
                        range(first, last, step)?;
                    }
                    Find::Keynum {
                        numkeys,
                        first: off,
                        step,
                    } => {
                        let at = first.saturating_add(numkeys);
                        let n: i64 = args
                            .get(at as usize)
                            .and_then(|n| std::str::from_utf8(n).ok()?.parse().ok())
                            .filter(|&n: &i64| n >= 0)
                            .ok_or(Malformed)?;
                        if n == 0 {
                            continue;
                        }
                        let start = first.saturating_add(off);
                        let last = start.saturating_add((n - 1).saturating_mul(step));
                        range(start, last, step)?;
                    }
                }
            }
            Ok(())
        }
    }
}

fn eq(args: &[&[u8]], i: i64, keyword: &[u8]) -> bool {
    args.get(i as usize)
        .is_some_and(|a| a.eq_ignore_ascii_case(keyword))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bulk(s: &str) -> Value {
        Value::Bulk(s.as_bytes().to_vec())
    }

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(pairs.iter().map(|(k, v)| (bulk(k), v.clone())).collect())
    }

    fn index(i: i64) -> Value {
        map(&[
            ("type", bulk("index")),
            ("spec", map(&[("index", Value::Int(i))])),
        ])
    }

    fn keyword(k: &str, from: i64) -> Value {
        map(&[
            ("type", bulk("keyword")),
            (
                "spec",
                map(&[("keyword", bulk(k)), ("startfrom", Value::Int(from))]),
            ),
        ])
    }

    fn range(last: i64, step: i64, limit: i64) -> Value {
        map(&[
            ("type", bulk("range")),
            (
                "spec",
                map(&[
                    ("lastkey", Value::Int(last)),
                    ("keystep", Value::Int(step)),
                    ("limit", Value::Int(limit)),
                ]),
            ),
        ])
    }

    fn keynum(idx: i64, first: i64, step: i64) -> Value {
        map(&[
            ("type", bulk("keynum")),
            (
                "spec",
                map(&[
                    ("keynumidx", Value::Int(idx)),
                    ("firstkey", Value::Int(first)),
                    ("keystep", Value::Int(step)),
                ]),
            ),
        ])
    }

    fn spec(begin: Value, find: Value) -> Value {
        map(&[("begin_search", begin), ("find_keys", find)])
    }

    fn command(name: &str, flags: &[&str], specs: Vec<Value>, subs: Vec<Value>) -> Value {
        Value::Array(vec![
            bulk(name),
            Value::Int(-2),
            Value::Set(flags.iter().map(|f| Value::Status((*f).into())).collect()),
            Value::Int(0),
            Value::Int(0),
            Value::Int(0),
            Value::Set(vec![]),
            Value::Set(vec![]),
            Value::Array(specs),
            Value::Array(subs),
        ])
    }

    /// A table as Redis 7.0 describes these commands.
    fn table() -> KeyTable {
        KeyTable::parse(&Value::Array(vec![
            command(
                "get",
                &["readonly"],
                vec![spec(index(1), range(0, 1, 0))],
                vec![],
            ),
            command(
                "mset",
                &["write"],
                vec![spec(index(1), range(-1, 2, 0))],
                vec![],
            ),
            command(
                "eval",
                &["movablekeys"],
                vec![spec(index(2), keynum(0, 1, 1))],
                vec![],
            ),
            command(
                "xread",
                &["movablekeys"],
                vec![spec(keyword("STREAMS", 1), range(-1, 1, 2))],
                vec![],
            ),
            command(
                "zunionstore",
                &["movablekeys"],
                vec![
                    spec(index(1), range(0, 1, 0)),
                    spec(index(2), keynum(0, 1, 1)),
                ],
                vec![],
            ),
            command(
                "georadius",
                &["movablekeys"],
                vec![
                    spec(index(1), range(0, 1, 0)),
                    spec(keyword("STORE", 6), range(0, 1, 0)),
                ],
                vec![],
            ),
            command("ping", &["fast"], vec![], vec![]),
            command(
                "object",
                &[],
                vec![],
                vec![command(
                    "object|encoding",
                    &["readonly"],
                    vec![spec(index(2), range(0, 1, 0))],
                    vec![],
                )],
            ),
            // The unknown spec of SORT's BY patterns is left out.
            command(
                "sort",
                &["movablekeys"],
                vec![
                    spec(index(1), range(0, 1, 0)),
                    spec(
                        map(&[("type", bulk("unknown")), ("spec", map(&[]))]),
                        map(&[("type", bulk("unknown")), ("spec", map(&[]))]),
                    ),
                ],
                vec![],
            ),
        ]))
    }

    fn keys(t: &KeyTable, line: &str) -> Result<Vec<String>, Malformed> {
        let upper: Vec<Vec<u8>> = line
            .split(' ')
            .enumerate()
            .map(|(i, a)| {
                if i == 0 {
                    a.to_ascii_uppercase().into_bytes()
                } else {
                    a.as_bytes().to_vec()
                }
            })
            .collect();
        let args: Vec<&[u8]> = upper.iter().map(Vec::as_slice).collect();
        let info = t.info(&args).expect("known command");
        let mut out = Vec::new();
        for_each_key(info, &args, |k| {
            out.push(String::from_utf8(k.to_vec()).unwrap())
        })?;
        Ok(out)
    }

    #[test]
    fn finds_keys_as_redis_does() {
        let t = table();
        assert_eq!(t.len(), 10);
        assert_eq!(keys(&t, "get k").unwrap(), ["k"]);
        assert_eq!(keys(&t, "mset a 1 b 2").unwrap(), ["a", "b"]);
        assert_eq!(keys(&t, "eval s 2 a b x").unwrap(), ["a", "b"]);
        assert_eq!(keys(&t, "eval s 0 x").unwrap(), Vec::<String>::new());
        assert_eq!(
            keys(&t, "xread COUNT 2 streams s1 s2 0 0").unwrap(),
            ["s1", "s2"]
        );
        assert_eq!(keys(&t, "zunionstore d 2 a b").unwrap(), ["d", "a", "b"]);
        assert_eq!(keys(&t, "georadius g 1 2 3 m").unwrap(), ["g"]);
        assert_eq!(
            keys(&t, "georadius g 1 2 3 m STORE out").unwrap(),
            ["g", "out"]
        );
        assert_eq!(keys(&t, "ping").unwrap(), Vec::<String>::new());
        assert_eq!(keys(&t, "object encoding k").unwrap(), ["k"]);
        assert_eq!(keys(&t, "sort k BY w_*").unwrap(), ["k"]);
    }

    #[test]
    fn malformed_arguments() {
        let t = table();
        assert_eq!(keys(&t, "get"), Err(Malformed));
        assert_eq!(keys(&t, "eval s x"), Err(Malformed));
        assert_eq!(keys(&t, "eval s 3 a b"), Err(Malformed));
        assert_eq!(keys(&t, "eval s -1"), Err(Malformed));
    }

    #[test]
    fn redis_6_table() {
        let row = |name: &str, flags: &[&str], first, last, step| {
            Value::Array(vec![
                bulk(name),
                Value::Int(-2),
                Value::Set(flags.iter().map(|f| Value::Status((*f).into())).collect()),
                Value::Int(first),
                Value::Int(last),
                Value::Int(step),
                Value::Set(vec![]),
            ])
        };
        let t = KeyTable::parse(&Value::Array(vec![
            row("get", &["readonly"], 1, 1, 1),
            row("mset", &["write"], 1, -1, 2),
            row("eval", &["movablekeys"], 0, 0, 0),
            row("zunionstore", &["movablekeys"], 1, 1, 1),
            row("ping", &[], 0, 0, 0),
        ]));
        assert_eq!(keys(&t, "get k").unwrap(), ["k"]);
        assert_eq!(keys(&t, "mset a 1 b 2").unwrap(), ["a", "b"]);
        assert_eq!(keys(&t, "eval s 1 a").unwrap(), ["a"]);
        assert_eq!(keys(&t, "ping").unwrap(), Vec::<String>::new());
        assert_eq!(
            t.info(&[b"ZUNIONSTORE", b"d", b"1", b"a"]),
            Some(&KeyInfo::Server)
        );
        assert_eq!(t.info(&[b"NOPE"]), None);
    }
}

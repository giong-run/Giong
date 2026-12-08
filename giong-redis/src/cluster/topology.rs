//! The cluster's shape: which primary serves which slots (`CLUSTER SLOTS`),
//! and the redirections (`MOVED`, `ASK`) that say it changed.

use crate::value::Value;

/// A node's address, as the cluster announces it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Addr {
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl std::fmt::Display for Addr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

/// A range of slots and the primary that serves it.
#[derive(Debug, PartialEq)]
pub(crate) struct SlotRange {
    pub(crate) start: u16,
    pub(crate) end: u16,
    pub(crate) primary: Addr,
}

/// The host to use for an endpoint the node did not name: an empty one, a
/// nil, or `?` (`cluster-preferred-endpoint-type unknown-endpoint`) mean
/// the host the answer came from.
fn endpoint(v: &Value, asked: &str) -> Option<String> {
    let host = match v {
        Value::Nil => "",
        Value::Bulk(b) => std::str::from_utf8(b).ok()?,
        Value::Status(s) => s,
        _ => return None,
    };
    Some(if host.is_empty() || host == "?" {
        asked.to_owned()
    } else {
        host.to_owned()
    })
}

/// Reads the answer to `CLUSTER SLOTS` from the node at `asked`. `None`
/// when it is not one: a server that is not part of a cluster answers with
/// an error before this.
pub(crate) fn parse_slots(reply: &Value, asked: &str) -> Option<Vec<SlotRange>> {
    let Value::Array(ranges) = reply else {
        return None;
    };
    let mut out = Vec::with_capacity(ranges.len());
    for r in ranges {
        let Value::Array(r) = r else { return None };
        let start = int(r.first()?)?;
        let end = int(r.get(1)?)?;
        if start > end || end >= crate::cluster::slot::SLOTS as i64 || start < 0 {
            return None;
        }
        let Value::Array(node) = r.get(2)? else {
            return None;
        };
        let host = endpoint(node.first()?, asked)?;
        let port = u16::try_from(int(node.get(1)?)?).ok()?;
        out.push(SlotRange {
            start: start as u16,
            end: end as u16,
            primary: Addr { host, port },
        });
    }
    Some(out)
}

fn int(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) => Some(*i),
        _ => None,
    }
}

/// A redirection: the error message of `MOVED` or `ASK`, `3999
/// 127.0.0.1:6381`, read as the slot and where it is served. An empty host
/// (`:6381`, an unknown endpoint) means the host of the node that answered.
pub(crate) fn parse_redirect(message: &str, asked: &str) -> Option<(u16, Addr)> {
    let (slot, addr) = message.trim().split_once(' ')?;
    let slot: u16 = slot.parse().ok()?;
    if usize::from(slot) >= crate::cluster::slot::SLOTS {
        return None;
    }
    let (host, port) = addr.trim().rsplit_once(':')?;
    let port = port.parse().ok()?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let host = if host.is_empty() || host == "?" {
        asked
    } else {
        host
    };
    Some((
        slot,
        Addr {
            host: host.to_owned(),
            port,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bulk(s: &str) -> Value {
        Value::Bulk(s.as_bytes().to_vec())
    }

    #[test]
    fn reads_cluster_slots() {
        let node = |host: Value, port, id: &str| {
            Value::Array(vec![host, Value::Int(port), bulk(id), Value::Map(vec![])])
        };
        let reply = Value::Array(vec![
            Value::Array(vec![
                Value::Int(0),
                Value::Int(5460),
                node(bulk("10.0.0.1"), 7001, "a"),
                node(bulk("10.0.0.4"), 7004, "d"),
            ]),
            Value::Array(vec![
                Value::Int(5461),
                Value::Int(16383),
                node(bulk(""), 7002, "b"),
            ]),
            Value::Array(vec![
                Value::Int(100),
                Value::Int(100),
                node(Value::Nil, 7003, "c"),
            ]),
        ]);
        let ranges = parse_slots(&reply, "seed.example").unwrap();
        assert_eq!(ranges.len(), 3);
        assert_eq!(
            ranges[0],
            SlotRange {
                start: 0,
                end: 5460,
                primary: Addr {
                    host: "10.0.0.1".into(),
                    port: 7001
                }
            }
        );
        assert_eq!(ranges[1].primary.host, "seed.example");
        assert_eq!(ranges[2].primary.host, "seed.example");
        assert_eq!(ranges[2].primary.port, 7003);
    }

    #[test]
    fn refuses_what_is_not_a_slot_map() {
        assert!(parse_slots(&Value::Nil, "h").is_none());
        let bad = |start, end| {
            Value::Array(vec![Value::Array(vec![
                Value::Int(start),
                Value::Int(end),
                Value::Array(vec![bulk("h"), Value::Int(1)]),
            ])])
        };
        assert!(parse_slots(&bad(5, 4), "h").is_none());
        assert!(parse_slots(&bad(0, 16384), "h").is_none());
        assert!(parse_slots(&bad(-1, 3), "h").is_none());
        assert!(parse_slots(&Value::Array(vec![]), "h").unwrap().is_empty());
    }

    #[test]
    fn reads_redirections() {
        let (slot, addr) = parse_redirect("3999 127.0.0.1:6381", "x").unwrap();
        assert_eq!(slot, 3999);
        assert_eq!(addr.to_string(), "127.0.0.1:6381");
        let (_, addr) = parse_redirect("1 ::1:7000", "x").unwrap();
        assert_eq!((addr.host.as_str(), addr.port), ("::1", 7000));
        assert_eq!(addr.to_string(), "[::1]:7000");
        let (_, addr) = parse_redirect("1 :7000", "node.example").unwrap();
        assert_eq!(addr.host, "node.example");
        let (_, addr) = parse_redirect("1 ?:7000", "node.example").unwrap();
        assert_eq!(addr.host, "node.example");
        assert!(parse_redirect("16384 h:1", "x").is_none());
        assert!(parse_redirect("1 h", "x").is_none());
        assert!(parse_redirect("x h:1", "x").is_none());
        assert!(parse_redirect("1 h:99999", "x").is_none());
    }
}

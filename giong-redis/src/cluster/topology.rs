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

/// Whether the node at `asked`, which answered `CLUSTER SLOTS` with `slots`
/// and `CLUSTER NODES` with `nodes`, lists a node of the cluster at `addr`.
///
/// `CLUSTER NODES` has the nodes that serve no slot too, such as one that
/// takes over its first. Its lines are `<id> <ip>:<port>@<bus port>[,<host
/// name>] <flags> ...`, and do not say which of a node's names the cluster
/// announces: `CLUSTER SLOTS` does. Where that names no host, the ones to
/// use are `asked` with each node's port, and the addresses are those that
/// the nodes know each other by, which may lead elsewhere from here.
pub(crate) fn lists(slots: &Value, nodes: &Value, addr: &Addr, asked: &str) -> bool {
    let ranges = parse_slots(slots, asked).unwrap_or_default();
    if ranges.iter().any(|r| r.primary == *addr) {
        return true;
    }
    // Nothing when an ACL does not allow the command.
    let nodes = nodes.as_str().unwrap_or_default();
    let unnamed = names_no_host(slots);
    nodes.lines().any(|line| {
        let mut fields = line.split(' ').skip(1);
        let (Some(at), Some(flags)) = (fields.next(), fields.next()) else {
            return false;
        };
        // `CLUSTER MEET` lists whatever address it is given, until that
        // has answered as a node.
        if flags.split(',').any(|f| f == "handshake" || f == "noaddr") {
            return false;
        }
        let mut names = at.split(',');
        let first = names.next().unwrap_or_default();
        let name = names.next().unwrap_or_default();
        let Some((ip, port)) = first.split('@').next().and_then(|a| a.rsplit_once(':')) else {
            return false;
        };
        // A node that has not learned its own address yet lists none.
        let by_ip = if unnamed || ip.is_empty() {
            addr.host == asked
        } else {
            addr.host == ip
        };
        port.parse() == Ok(addr.port) && (by_ip || (!name.is_empty() && addr.host == name))
    })
}

/// Whether an answer to `CLUSTER SLOTS` leaves out the host of a node.
fn names_no_host(slots: &Value) -> bool {
    let Value::Array(ranges) = slots else {
        return false;
    };
    ranges.iter().any(|r| match r {
        Value::Array(r) => match r.get(2) {
            Some(Value::Array(node)) => {
                node.first().and_then(|h| endpoint(h, "")).as_deref() == Some("")
            }
            _ => false,
        },
        _ => false,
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
    fn lists_the_nodes_of_the_cluster_alone() {
        let text = |s: &str| Value::Verbatim {
            format: "txt".into(),
            text: s.into(),
        };
        let slots = |host: Value| {
            Value::Array(vec![Value::Array(vec![
                Value::Int(0),
                Value::Int(16383),
                Value::Array(vec![host, Value::Int(7001), bulk("a")]),
            ])])
        };
        // Redis 7 with host names, a node that serves no slot, one being
        // met, one whose address is not known; then Redis 3 and 6.
        let nodes = text(
            "a 10.0.0.1:7001@17001,one.internal myself,master - 0 0 1 connected 0-16383\n\
             b 10.0.0.2:7002@17002,two.internal,shard-id=x master - 0 0 2 connected\n\
             c 10.0.0.3:7003@17003 handshake - 0 0 0 disconnected\n\
             d :0@0 master,noaddr - 0 0 4 disconnected\n\
             e 10.0.0.5:7005 slave a 0 0 1 connected\n\
             f ::1:7006@17006 master,fail? - 0 0 6 connected\n",
        );
        let at = |host: &str, port| Addr {
            host: host.into(),
            port,
        };
        let named = slots(bulk("10.0.0.1"));
        let lists_named = |host, port| lists(&named, &nodes, &at(host, port), "10.0.0.1");
        for (host, port) in [
            ("10.0.0.1", 7001),
            ("10.0.0.2", 7002),
            ("two.internal", 7002),
            ("10.0.0.5", 7005),
            ("::1", 7006),
        ] {
            assert!(lists_named(host, port), "{host} {port}");
        }
        for (host, port) in [
            // The host of the node that answered, with another's port.
            ("10.0.0.1", 7002),
            ("10.0.0.2", 7001),
            ("10.0.0.2", 17002),
            ("shard-id=x", 7002),
            ("10.0.0.3", 7003),
            ("", 0),
            ("10.0.0.1", 0),
            ("10.0.0.9", 7002),
        ] {
            assert!(!lists_named(host, port), "{host} {port}");
        }
        // The cluster names no hosts: each node is where the answer came
        // from, at its own port.
        for unnamed in [slots(Value::Nil), slots(bulk("")), slots(bulk("?"))] {
            let lists = |host, port| lists(&unnamed, &nodes, &at(host, port), "gate.example");
            assert!(lists("gate.example", 7001));
            assert!(lists("gate.example", 7002));
            assert!(lists("two.internal", 7002));
            assert!(!lists("gate.example", 7003));
            assert!(!lists("gate.example", 7999));
            assert!(!lists("10.0.0.2", 7002));
        }
        // Without CLUSTER NODES, what serves slots is still listed.
        let refused = Value::Error(crate::error::ServerError::new("NOPERM no".to_owned()));
        assert!(lists(&named, &refused, &at("10.0.0.1", 7001), "x"));
        assert!(!lists(&named, &refused, &at("10.0.0.2", 7002), "x"));
        // A node that does not know its own address.
        let alone = text("a :7001@17001 myself,master - 0 0 1 connected");
        assert!(lists(&Value::Nil, &alone, &at("h", 7001), "h"));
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

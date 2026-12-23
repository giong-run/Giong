//! Anthropic's Message Batches: the requests go in one body, the results
//! come as one file.

use giong_json::Value;

use super::{
    ask, batch_id, is_id, number, read_json, wrong_line, Fault, Found, Item, Lines, Progress, Rest,
};
use crate::error::Error;
use crate::Backend;

const PATH: &str = "/v1/messages/batches";

/// Adds job number `n` to `body`, the requests of the batch `tag`.
pub(super) fn add_item(body: &mut String, tag: &str, n: usize, request: &str) {
    body.push_str(if body.is_empty() {
        "{\"requests\":["
    } else {
        ","
    });
    body.push_str(&format!("{{\"custom_id\":\"{tag}-{n}\",\"params\":"));
    body.push_str(request);
    body.push('}');
}

/// Sends the batch: the provider's ID for it.
pub(super) async fn submit(backend: &Backend, mut body: String) -> Result<String, Fault> {
    body.push_str("]}");
    let body = ("application/json", body.into_bytes());
    let answer = ask(backend, "POST", PATH, Some(body)).await?;
    batch_id(&read_json(answer, backend).await?)
}

pub(super) async fn progress(backend: &Backend, id: &str) -> Result<Progress, Fault> {
    let path = format!("{PATH}/{id}");
    let v = read_json(ask(backend, "GET", &path, None).await?, backend).await?;
    Ok(match v.get("processing_status").and_then(Value::as_str) {
        Some("ended") => Progress::Ended {
            results: vec![format!("{path}/results")],
            rest: Rest::CutOff,
        },
        _ => Progress::Running {
            ending: v
                .get("cancel_initiated_at")
                .and_then(Value::as_str)
                .is_some(),
        },
    })
}

pub(super) async fn cancel(backend: &Backend, id: &str) -> Result<(), Fault> {
    let path = format!("{PATH}/{id}/cancel");
    ask(backend, "POST", &path, None).await.map(drop)
}

pub(super) async fn delete(backend: &Backend, id: &str) -> Result<(), Fault> {
    let path = format!("{PATH}/{id}");
    ask(backend, "DELETE", &path, None).await.map(drop)
}

/// Looks for the batch `tag` of `n` requests, made at `since` or later.
///
/// The list tells of a batch when it was made and how many requests it
/// has, but not its tag: that is in the results alone. So each batch that
/// may be this one is waited for; `others` are those found not to be.
pub(super) async fn find(
    backend: &Backend,
    tag: &str,
    since: u64,
    n: u64,
    known: &dyn Fn(&str) -> bool,
    others: &mut Vec<String>,
) -> Result<Found, Fault> {
    let mut running = false;
    let mut path = format!("{PATH}?limit=100");
    loop {
        let page = read_json(ask(backend, "GET", &path, None).await?, backend).await?;
        let batches = page.get("data").and_then(Value::as_array);
        // The newest come first.
        let mut older = false;
        for b in batches.into_iter().flatten() {
            let made = b.get("created_at").and_then(Value::as_str);
            if made.and_then(seconds).is_some_and(|t| t < since) {
                older = true;
                break;
            }
            let id = batch_id(b)?;
            if requests(b) != n || others.contains(&id) || known(&id) {
                continue;
            }
            if b.get("processing_status").and_then(Value::as_str) != Some("ended") {
                running = true;
                continue;
            }
            if has_tag(backend, &id, tag).await? {
                return Ok(Found::Here(id));
            }
            others.push(id);
        }
        let more = page.get("has_more").and_then(Value::as_bool) == Some(true);
        match page.get("last_id").and_then(Value::as_str) {
            Some(last) if more && !older && is_id(last) => {
                path = format!("{PATH}?limit=100&after_id={last}");
            }
            _ if running => return Ok(Found::Perhaps),
            _ => return Ok(Found::Nowhere),
        }
    }
}

/// How many requests a batch has.
fn requests(batch: &Value) -> u64 {
    let counts = batch.get("request_counts").and_then(Value::as_object);
    let each = counts.into_iter().flat_map(|c| c.values());
    each.filter_map(Value::as_u64).sum()
}

/// Whether the results of the ended batch `id` have the tag `tag`.
async fn has_tag(backend: &Backend, id: &str, tag: &str) -> Result<bool, Fault> {
    // Every item of a batch of this run has it.
    let mut results = Lines::new(backend, vec![format!("{PATH}/{id}/results")]);
    match results.next().await {
        Ok(Some(line)) => Ok(item(&line, tag)?.is_some()),
        Ok(None) | Err(Fault::Gone(_) | Fault::Refused(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// One line of a batch's results: the item's number and what came of it;
/// `None` for an item without the tag.
pub(super) fn item(line: &[u8], tag: &str) -> Result<Option<(usize, Item)>, Error> {
    let v = giong_json::parse_bytes(line).map_err(|_| wrong_line("is not JSON"))?;
    let Some(n) = number(&v, tag) else {
        return Ok(None);
    };
    let kind = v.pointer("/result/type").and_then(Value::as_str);
    let item = match kind {
        Some("succeeded") => match v.pointer("/result/message") {
            Some(message) => Item::Answered(giong_json::to_string(message)),
            None => return Err(wrong_line("has no message")),
        },
        Some("errored") => {
            let text = |path: &str| v.pointer(path).and_then(Value::as_str);
            let kind = text("/result/error/error/type").unwrap_or("error");
            let message = text("/result/error/error/message").unwrap_or_default();
            let short: String = message.chars().take(400).collect();
            let why = format!("the provider answered {kind}: {short}");
            match kind {
                "invalid_request_error" | "request_too_large" => Item::Refused(why),
                "authentication_error"
                | "permission_error"
                | "billing_error"
                | "not_found_error" => Item::Stop(why),
                _ => Item::Failed(why),
            }
        }
        Some("canceled") => Item::Canceled,
        Some("expired") => Item::Expired,
        _ => {
            return Err(wrong_line(
                "has a type of result this version does not know",
            ))
        }
    };
    Ok(Some((n, item)))
}

/// An RFC 3339 time as seconds since 1970.
fn seconds(time: &str) -> Option<u64> {
    let b = time.as_bytes();
    let n = |from: usize, to: usize| time.get(from..to)?.parse::<i64>().ok();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (y, m, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    // Days since 1970 in the Gregorian calendar, with years from March on.
    let y = if m <= 2 { y - 1 } else { y };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * ((m + 9) % 12) + 2) / 5 + d - 719_469;
    let mut t = days * 86_400 + n(11, 13)? * 3600 + n(14, 16)? * 60 + n(17, 19)?;
    let zone = &time[19..];
    let zone = &zone[zone.find(['Z', 'z', '+', '-'])?..];
    if let Some(sign) = zone.strip_prefix(['+', '-']) {
        let (h, m) = sign.split_once(':')?;
        let off = h.parse::<i64>().ok()? * 3600 + m.parse::<i64>().ok()? * 60;
        t += if zone.starts_with('+') { -off } else { off };
    }
    u64::try_from(t).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_read() {
        for (time, want) in [
            ("1970-01-01T00:00:00Z", Some(0)),
            ("2024-09-24T18:37:24.100435Z", Some(1_727_203_044)),
            ("2024-02-29T23:59:59Z", Some(1_709_251_199)),
            ("2024-03-01T00:00:00Z", Some(1_709_251_200)),
            ("2026-12-23T08:00:00+07:00", Some(1_797_987_600)),
            ("2026-12-22T20:00:00.5-05:00", Some(1_797_987_600)),
            ("2024-09-24", None),
            ("2024-09-24T18:37:24", None),
            ("not a time, but long enough", None),
        ] {
            assert_eq!(seconds(time), want, "{time}");
        }
    }

    #[test]
    fn a_result_says_what_becomes_of_the_job() {
        let read = |result: &str| {
            let line = format!(r#"{{"custom_id":"ab12-7","result":{result}}}"#);
            item(line.as_bytes(), "ab12")
        };
        let errored = |kind: &str| {
            read(&format!(
                r#"{{"type":"errored","error":{{"type":"error","error":{{"type":"{kind}","message":"why"}}}}}}"#
            ))
            .unwrap()
            .unwrap()
            .1
        };
        assert_eq!(
            read(r#"{"type":"succeeded","message":{"id":"m","n":1.50}}"#).unwrap(),
            Some((7, Item::Answered(r#"{"id":"m","n":1.50}"#.into())))
        );
        assert_eq!(
            read(r#"{"type":"expired"}"#).unwrap(),
            Some((7, Item::Expired))
        );
        assert_eq!(
            read(r#"{"type":"canceled"}"#).unwrap(),
            Some((7, Item::Canceled))
        );
        assert!(matches!(errored("invalid_request_error"), Item::Refused(w) if w.contains("why")));
        assert!(matches!(errored("api_error"), Item::Failed(_)));
        assert!(matches!(errored("overloaded_error"), Item::Failed(_)));
        assert!(matches!(errored("not_found_error"), Item::Stop(_)));
        assert!(read(r#"{"type":"new"}"#).is_err());
        for other in ["ab1-7", "ab123-7", "ab12-x", "ab12"] {
            let line = format!(r#"{{"custom_id":"{other}","result":{{"type":"expired"}}}}"#);
            assert_eq!(item(line.as_bytes(), "ab12").unwrap(), None, "{other}");
        }
    }
}

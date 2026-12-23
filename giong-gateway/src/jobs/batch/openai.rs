//! OpenAI's Batch API: the requests are a file, one JSON object a line, and
//! so are the results: one file of answers, one of errors. A batch can
//! carry words of ours (`metadata`), so a lost one is found by its tag.

use giong_json::Value;

use super::{
    ask, batch_id, is_id, number, read_json, wrong_line, Fault, Found, Item, Progress, Rest,
};
use crate::error::{Error, ErrorKind};
use crate::jobs::Api;
use crate::Backend;

const PATH: &str = "/v1/batches";
/// The name of the tag among a batch's `metadata`.
const TAG: &str = "giong_jobs_tag";
/// When the file of the requests goes by itself, should the run never come
/// to delete it: 30 days, the most a file of results is kept too.
const KEPT: &str = "2592000";
/// How far back the list is read, in pages of 100.
const MAX_PAGES: usize = 100;

/// Adds job number `n` to `body`, the file of the batch `tag`.
pub(super) fn add_item(body: &mut String, tag: &str, n: usize, api: Api, request: &str) {
    body.push_str(&format!(
        "{{\"custom_id\":\"{tag}-{n}\",\"method\":\"POST\",\"url\":\"{}\",\"body\":",
        api.path()
    ));
    // In JSON a line break is white space between two tokens, never a part
    // of a string.
    body.extend(request.chars().map(|c| match c {
        '\n' | '\r' => ' ',
        c => c,
    }));
    body.push_str("}\n");
}

/// Uploads the file and sends the batch: the provider's ID for it.
pub(super) async fn submit(
    backend: &Backend,
    tag: &str,
    api: Api,
    body: String,
) -> Result<String, Fault> {
    let file = match upload(backend, tag, body).await {
        // The batch itself was not asked for yet.
        Err(Fault::Later { e, after, .. }) => {
            return Err(Fault::Later {
                e,
                after,
                maybe: false,
            })
        }
        other => other?,
    };
    let batch = format!(
        "{{\"input_file_id\":\"{file}\",\"endpoint\":\"{}\",\"completion_window\":\"24h\",\
         \"metadata\":{{\"{TAG}\":\"{tag}\"}}}}",
        api.path()
    );
    let sent = match ask(
        backend,
        "POST",
        PATH,
        Some(("application/json", batch.into_bytes())),
    )
    .await
    {
        Ok(answer) => read_json(answer, backend).await,
        Err(e) => Err(e),
    };
    match sent {
        Ok(v) => batch_id(&v),
        Err(e) => {
            if !matches!(e, Fault::Later { maybe: true, .. }) {
                // No batch has the file. One that stays expires.
                let _ = ask(backend, "DELETE", &format!("/v1/files/{file}"), None).await;
            }
            Err(e)
        }
    }
}

async fn upload(backend: &Backend, tag: &str, lines: String) -> Result<String, Fault> {
    let boundary = format!("giong-{tag}");
    let mut body = Vec::with_capacity(lines.len() + 1024);
    for (name, value) in [
        ("purpose", "batch"),
        ("expires_after[anchor]", "created_at"),
        ("expires_after[seconds]", KEPT),
    ] {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\ncontent-disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\ncontent-disposition: form-data; name=\"file\"; \
             filename=\"giong-{tag}.jsonl\"\r\ncontent-type: application/jsonl\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(lines.as_bytes());
    drop(lines);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let kind = format!("multipart/form-data; boundary={boundary}");
    let answer = ask(backend, "POST", "/v1/files", Some((&kind, body))).await?;
    batch_id(&read_json(answer, backend).await?)
}

/// The batch's files: requests, answers, errors.
fn files(batch: &Value) -> [Option<&str>; 3] {
    ["input_file_id", "output_file_id", "error_file_id"].map(|name| {
        let id = batch.get(name).and_then(Value::as_str);
        id.filter(|id| is_id(id))
    })
}

pub(super) async fn progress(backend: &Backend, id: &str) -> Result<Progress, Fault> {
    let path = format!("{PATH}/{id}");
    let v = read_json(ask(backend, "GET", &path, None).await?, backend).await?;
    let status = v.get("status").and_then(Value::as_str).unwrap_or_default();
    Ok(match status {
        "completed" | "expired" | "cancelled" => {
            let [_, answers, errors] = files(&v);
            let results = answers.into_iter().chain(errors);
            Progress::Ended {
                results: results.map(|f| format!("/v1/files/{f}/content")).collect(),
                rest: match status {
                    "completed" => Rest::CutOff,
                    "cancelled" => Rest::Canceled,
                    _ => Rest::NotWorkedOn,
                },
            }
        }
        "failed" => Progress::Rejected(rejected(&v)),
        _ => Progress::Running {
            ending: status == "cancelling",
        },
    })
}

/// Why the provider would not begin a batch.
fn rejected(batch: &Value) -> Fault {
    let errors = batch.pointer("/errors/data").and_then(Value::as_array);
    let mut full = false;
    let mut said = String::from("the provider looked at its file and failed it:");
    for e in errors.into_iter().flatten().take(3) {
        let text = |name: &str| e.get(name).and_then(Value::as_str).unwrap_or_default();
        full |= text("code") == "token_limit_exceeded";
        let message: String = text("message").chars().take(400).collect();
        said.push_str(&format!(" {}: {message}", text("code")));
        if let Some(line) = e.get("line").and_then(Value::as_u64) {
            said.push_str(&format!(" (line {line})"));
        }
    }
    let e = Error::new(ErrorKind::EngineFailed, said);
    if full {
        Fault::Full(e)
    } else {
        Fault::Refused(e)
    }
}

pub(super) async fn cancel(backend: &Backend, id: &str) -> Result<(), Fault> {
    let path = format!("{PATH}/{id}/cancel");
    ask(backend, "POST", &path, None).await.map(drop)
}

/// Deletes the batch's files: what it says of itself, its tag and counts,
/// cannot be.
pub(super) async fn delete(backend: &Backend, id: &str) -> Result<(), Fault> {
    let path = format!("{PATH}/{id}");
    let v = read_json(ask(backend, "GET", &path, None).await?, backend).await?;
    for file in files(&v).into_iter().flatten() {
        match ask(backend, "DELETE", &format!("/v1/files/{file}"), None).await {
            Ok(_) | Err(Fault::Gone(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Looks for the batch `tag`, made at `since` or later.
pub(super) async fn find(backend: &Backend, tag: &str, since: u64) -> Result<Found, Fault> {
    let mut path = format!("{PATH}?limit=100");
    for _ in 0..MAX_PAGES {
        let page = read_json(ask(backend, "GET", &path, None).await?, backend).await?;
        let batches = page.get("data").and_then(Value::as_array);
        // The newest come first, though no document says so: a page of old
        // ones alone is taken for the end.
        let mut newer = false;
        let mut last = None;
        for b in batches.into_iter().flatten() {
            let its = b.get("metadata").and_then(|m| m.get(TAG));
            if its.and_then(Value::as_str) == Some(tag) {
                return batch_id(b).map(Found::Here);
            }
            newer |= b.get("created_at").and_then(Value::as_u64) >= Some(since);
            last = b.get("id").and_then(Value::as_str);
        }
        let more = page.get("has_more").and_then(Value::as_bool) == Some(true);
        match last {
            Some(last) if more && newer && is_id(last) => {
                path = format!("{PATH}?limit=100&after={last}");
            }
            _ => break,
        }
    }
    Ok(Found::Nowhere)
}

/// One line of a batch's results: the item's number and what came of it;
/// `None` for an item without the tag.
pub(super) fn item(line: &[u8], tag: &str) -> Result<Option<(usize, Item)>, Error> {
    let v = giong_json::parse_bytes(line).map_err(|_| wrong_line("is not JSON"))?;
    let Some(n) = number(&v, tag) else {
        return Ok(None);
    };
    let text = |path: &str| v.pointer(path).and_then(Value::as_str).unwrap_or_default();
    let short = |s: &str| -> String { s.chars().take(400).collect() };
    let status = v.pointer("/response/status_code").and_then(Value::as_u64);
    let item = match status {
        Some(200..=299) => match v.pointer("/response/body") {
            Some(body) => Item::Answered(giong_json::to_string(body)),
            None => return Err(wrong_line("has no answer")),
        },
        Some(status) => {
            let message = short(text("/response/body/error/message"));
            let why = format!("the provider answered {status}: {message}");
            match status {
                400 | 413 | 422 => Item::Refused(why),
                401..=404 => Item::Stop(why),
                _ => Item::Failed(why),
            }
        }
        None => match text("/error/code") {
            "batch_expired" => Item::Expired,
            "batch_cancelled" => Item::Canceled,
            code => Item::Failed(format!(
                "the provider answered {code}: {}",
                short(text("/error/message"))
            )),
        },
    };
    Ok(Some((n, item)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_says_what_becomes_of_the_job() {
        let read = |rest: &str| {
            let line = format!(r#"{{"id":"batch_req_1","custom_id":"ab12-7",{rest}}}"#);
            let (n, item) = item(line.as_bytes(), "ab12").unwrap().unwrap();
            assert_eq!(n, 7);
            item
        };
        let status = |status: u16| {
            read(&format!(
                r#""response":{{"status_code":{status},"body":{{"error":{{"message":"why"}}}}}},"error":null"#
            ))
        };
        let answered =
            read(r#""response":{"status_code":200,"body":{"id":"c","n":1.50}},"error":null"#);
        assert_eq!(answered, Item::Answered(r#"{"id":"c","n":1.50}"#.into()));
        assert!(matches!(status(400), Item::Refused(w) if w.contains("400: why")));
        assert!(matches!(status(404), Item::Stop(_)));
        assert!(matches!(status(429), Item::Failed(_)));
        assert!(matches!(status(500), Item::Failed(_)));
        let error = |code: &str| {
            read(&format!(
                r#""response":null,"error":{{"code":"{code}","message":"This request..."}}"#
            ))
        };
        assert_eq!(error("batch_expired"), Item::Expired);
        assert_eq!(error("batch_cancelled"), Item::Canceled);
        assert!(matches!(error("other"), Item::Failed(w) if w.contains("other: This")));
        assert_eq!(item(br#"{"custom_id":"other-7"}"#, "ab12").unwrap(), None);
    }

    #[test]
    fn a_request_is_one_line_of_the_file() {
        let mut body = String::new();
        let request = "{\r\n  \"model\": \"m\",\n  \"input\": \"a\\nb\"\n}";
        add_item(&mut body, "ab12", 0, Api::Responses, request);
        add_item(&mut body, "ab12", 1, Api::Responses, "{}");
        let lines: Vec<_> = body.lines().collect();
        assert_eq!(lines.len(), 2);
        let v = giong_json::parse(lines[0]).unwrap();
        assert_eq!(v["custom_id"], "ab12-0");
        assert_eq!(v["url"], "/v1/responses");
        assert_eq!(v["body"], giong_json::parse(request).unwrap());
    }

    #[test]
    fn a_full_account_is_waited_for_and_a_wrong_file_is_not() {
        let batch = |code: &str| {
            let b = format!(
                r#"{{"status":"failed","errors":{{"object":"list","data":[{{"code":"{code}","message":"why","line":3}}]}}}}"#
            );
            rejected(&giong_json::parse(&b).unwrap())
        };
        assert!(matches!(batch("token_limit_exceeded"), Fault::Full(_)));
        let Fault::Refused(e) = batch("model_not_found") else {
            panic!("not refused");
        };
        assert!(e.detail().ends_with("model_not_found: why (line 3)"), "{e}");
    }
}

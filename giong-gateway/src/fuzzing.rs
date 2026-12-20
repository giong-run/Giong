//! What the fuzz targets run, also run on their seeds by the tests. Not
//! part of the API: built only for `cargo fuzz` (`--cfg fuzzing`) and the
//! tests.

/// Scans `data` as a request body and checks the scanner judges it as
/// giong-json does: a body giong-json reads is accepted, with the same
/// `model` and `stream`, and a body the scanner accepts is one giong-json
/// reads (or refuses only for a key repeated below the top level, which the
/// scanner leaves to the engine). A model rewritten into an accepted body
/// leaves a body that scans to the new model and is otherwise unchanged.
/// The prompt's spans are the values of their fields, and hashing them
/// into blocks does not panic.
pub fn scan(data: &[u8]) {
    let scanned = crate::scan::scan(data);
    let parsed = giong_json::parse_bytes(data);
    match (&scanned, &parsed) {
        (Ok(s), Ok(v)) => {
            let obj = v.as_object().expect("the scanner accepts objects only");
            assert_eq!(
                s.model.as_deref(),
                obj.get("model").and_then(|m| m.as_str())
            );
            let stream = obj.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
            assert_eq!(s.stream, stream);
            let fields = [
                &["system", "instructions"][..],
                &["tools"],
                &["messages", "prompt", "input"],
            ];
            for (span, names) in s.prompt.iter().zip(fields) {
                let field = names.iter().find_map(|n| obj.get(n));
                match span {
                    Some(r) => {
                        let value = giong_json::parse_bytes(&data[r.clone()])
                            .expect("a prompt span is a JSON value");
                        assert!(names.iter().any(|n| obj.get(n) == Some(&value)));
                    }
                    None => assert!(field.is_none()),
                }
            }
            // Beside a `system`, an `instructions` is not the prompt's.
            if let (Some(system), Some(r)) = (obj.get("system"), &s.prompt[0]) {
                let value = giong_json::parse_bytes(&data[r.clone()]).unwrap();
                assert_eq!(&value, system);
            }
            let p = crate::route::Prompt::new(1, data, &s.prompt);
            let len: usize = s.prompt.iter().flatten().map(|r| r.len()).sum();
            assert_eq!(
                p.blocks.len(),
                (len / crate::route::BLOCK).min(crate::route::MAX_BLOCKS)
            );
        }
        (Ok(_), Err(e)) => assert_eq!(
            e.kind(),
            giong_json::ErrorKind::DuplicateKey,
            "the scanner accepts what giong-json refuses: {e}"
        ),
        (Err(e), Ok(v)) => {
            // Refused for what the gateway needs, not for the JSON.
            let obj = v.as_object();
            let typed = obj.is_some_and(|o| {
                o.get("model").is_some_and(|m| !m.is_string())
                    || o.get("stream")
                        .is_some_and(|s| !s.is_boolean() && !s.is_null())
            });
            assert!(
                obj.is_none() || typed,
                "the scanner refuses JSON giong-json reads: {e:?}"
            );
        }
        (Err(_), Err(_)) => {}
    }
    if let Ok(Scanned {
        model_span: Some(span),
        ..
    }) = &scanned
    {
        let out = crate::scan::replace_model(data, span.clone(), "rewritten \"model\"");
        let again = crate::scan::scan(&out).expect("a rewritten body scans");
        assert_eq!(again.model.as_deref(), Some("rewritten \"model\""));
        assert_eq!(&out[..span.start], &data[..span.start]);
        assert_eq!(
            &out[out.len() - (data.len() - span.end)..],
            &data[span.end..]
        );
    }
}

use crate::scan::Scanned;

/// Marks `data`, as a request body, for each provider's prompt cache
/// ([`Backend::cache_hints`](crate::Backend::cache_hints)): no panic; the
/// marked body still scans, to the same model, and reads as the body the
/// client sent with only the marks added (a `cache_control` on the
/// request, on the last block of its `system` or on its last tool; a
/// `prompt_cache_key`), none of them where the client had one.
pub fn cache_hints(data: &[u8]) {
    use crate::config::Engine;
    let Ok(scanned) = crate::scan::scan(data) else {
        return;
    };
    // A key repeated below the top level: the engine's to refuse.
    let Ok(before) = giong_json::parse_bytes(data) else {
        return;
    };
    for (engine, path) in [
        (Engine::Anthropic, "/v1/messages"),
        (Engine::OpenAi, "/v1/chat/completions"),
    ] {
        // Sent twice: the gateway marks what it has sent before.
        let seen = crate::cloud::Seen::new(8);
        let mut edits = Vec::new();
        crate::cloud::hints_seen(engine, path, data, &scanned, &mut Vec::new(), &seen);
        crate::cloud::hints_seen(engine, path, data, &scanned, &mut edits, &seen);
        if edits.is_empty() {
            continue;
        }
        let out = crate::scan::apply(data, edits);
        let again = crate::scan::scan(&out).expect("a marked body scans");
        assert_eq!(again.model, scanned.model);
        assert_eq!(again.stream, scanned.stream);
        let mut after = giong_json::parse_bytes(&out).expect("a marked body is JSON");
        let sent = before
            .as_object()
            .expect("the scanner accepts objects only");
        let marked = after.as_object_mut().expect("still an object");
        let mark = giong_json::parse(r#"{"type":"ephemeral"}"#).expect("JSON");
        // Take each mark out again, checking it is one of the gateway's.
        for key in ["cache_control", "prompt_cache_key"] {
            if !sent.contains_key(key) {
                if let Some(added) = marked.remove(key) {
                    assert!(
                        added == mark || added.as_str().is_some_and(|k| k.starts_with("giong-")),
                        "{added}"
                    );
                }
            }
        }
        let unmark = |block: &mut giong_json::Value| {
            let block = block.as_object_mut().expect("a marked block is an object");
            assert_eq!(block.remove("cache_control"), Some(mark.clone()));
        };
        for field in ["system", "tools"] {
            let (Some(was), Some(now)) = (sent.get(field), marked.get_mut(field)) else {
                continue;
            };
            if was == now {
                continue;
            }
            if was.is_string() {
                // A system string became one text block.
                let blocks = now.as_array_mut().expect("a marked system is an array");
                assert_eq!(blocks.len(), 1);
                unmark(&mut blocks[0]);
                assert_eq!(blocks[0]["type"], "text");
                assert_eq!(&blocks[0]["text"], was);
                *now = was.clone();
            } else {
                let last = now
                    .as_array_mut()
                    .and_then(|items| items.last_mut())
                    .expect("a marked array has a last item");
                unmark(last);
            }
        }
        assert_eq!(after, before, "{engine:?}");
    }
}

/// Reads `data` as a configuration file; when it reads, checks the
/// gateway it describes builds or is refused with `GIONG-E4400`.
pub fn config(data: &[u8]) {
    if let Ok(b) = crate::config::from_json(data) {
        if let Err(e) = b.build() {
            assert_eq!(e.kind(), crate::ErrorKind::Config);
        }
    }
}

/// Translates `data` as a Messages request: no panic; a request that
/// translates gives a Chat Completions body (an object with a model and
/// messages), and one that does not is refused as a bad request or as
/// untranslatable (`GIONG-E4408`, `GIONG-E4409`). The same bytes as a whole
/// Chat Completions answer translate back or fail with `GIONG-E4410`.
pub fn translate_request(data: &[u8]) {
    match crate::translate::request(data, None) {
        Ok(out) => {
            let v = giong_json::parse_bytes(&out).expect("a translated request is JSON");
            assert!(v["model"].is_string(), "{v}");
            assert!(v["messages"].is_array(), "{v}");
        }
        Err(e) => assert!(
            matches!(
                e.kind(),
                crate::ErrorKind::BadRequest | crate::ErrorKind::Untranslatable
            ),
            "{e}"
        ),
    }
    match crate::translate::response(data, "m") {
        Ok(out) => {
            let v = giong_json::parse_bytes(&out).expect("a translated answer is JSON");
            assert_eq!(v["type"], "message");
        }
        Err(e) => assert_eq!(e.kind(), crate::ErrorKind::EngineFailed, "{e}"),
    }
    let _ = crate::translate::error(500, data);
}

/// Feeds `data[1..]` to a stream translator whole and in pieces of
/// `data[0]` bytes: the same events come out either way, each one
/// `event: <name>`, then `data: <JSON object>`, then a blank line.
pub fn translate_stream(data: &[u8]) {
    let Some((&size, data)) = data.split_first() else {
        return;
    };
    let size = usize::from(size).max(1);
    let run = |pieces: &mut dyn Iterator<Item = &[u8]>| {
        let mut out = Vec::new();
        let mut s = crate::translate::Stream::new("m");
        for piece in pieces {
            if let Err(e) = s.feed(piece, &mut out) {
                return (out, Err(e.kind()));
            }
        }
        let end = s.finish(&mut out).map_err(|e| e.kind());
        (out, end)
    };
    let whole = run(&mut std::iter::once(data));
    let split = run(&mut data.chunks(size));
    assert_eq!(whole, split, "pieces of {size}");
    let text = std::str::from_utf8(&whole.0).expect("events are UTF-8");
    for event in text.split_terminator("\n\n") {
        let (name, json) = event.split_once('\n').expect("an event has two lines");
        assert!(name.starts_with("event: "), "{event}");
        let json = json.strip_prefix("data: ").expect("then its data");
        assert!(giong_json::parse(json).expect("data is JSON").is_object());
    }
}

/// Feeds `data[1..]` to the usage scanner of streamed answers whole and
/// in pieces of `data[0]` bytes: the same usage comes out either way, and
/// what it keeps between pieces stays bounded.
pub fn usage(data: &[u8]) {
    let Some((&size, data)) = data.split_first() else {
        return;
    };
    let size = usize::from(size).max(1);
    let mut whole = crate::limit::UsageScan::default();
    whole.feed(data);
    let mut split = crate::limit::UsageScan::default();
    for piece in data.chunks(size) {
        split.feed(piece);
        assert!(split.kept() <= crate::limit::MAX_EVENT + size);
    }
    assert_eq!(whole.usage(), split.usage(), "pieces of {size}");
}

/// What the Kubernetes API sends the endpoint picker: watch lines whole
/// and in pieces, events of the pods' and of the pool's watch, a pool
/// (`epp::fuzz::kube` says what must hold).
pub fn epp_kube(data: &[u8]) {
    crate::epp::fuzz::kube(data);
}

/// What a proxy sends the endpoint picker on one stream
/// (`epp::fuzz::exchange` says what must hold).
pub fn epp_exchange(data: &[u8]) {
    crate::epp::fuzz::exchange(data);
}

#[cfg(test)]
mod tests {
    #[test]
    fn seeds_pass() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds");
        for (target, run) in [
            ("scan", super::scan as fn(&[u8])),
            ("config", super::config),
            ("cache_hints", super::cache_hints),
            ("translate_request", super::translate_request),
            ("translate_stream", super::translate_stream),
            ("usage", super::usage),
            ("epp_kube", super::epp_kube),
            ("epp_exchange", super::epp_exchange),
        ] {
            let Ok(entries) = std::fs::read_dir(root.join(target)) else {
                continue; // run without the source tree
            };
            for e in entries {
                run(&std::fs::read(e.unwrap().path()).unwrap());
            }
        }
    }
}

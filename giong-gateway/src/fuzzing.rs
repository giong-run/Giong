//! What the fuzz targets run, also run on their seeds by the tests. Not
//! part of the API: built only for `cargo fuzz` (`--cfg fuzzing`) and the
//! tests.

/// Scans `data` as a request body and checks the scanner judges it as
/// giong-json does: a body giong-json reads is accepted, with the same
/// `model` and `stream`, and a body the scanner accepts is one giong-json
/// reads (or refuses only for a key repeated below the top level, which the
/// scanner leaves to the engine). A model rewritten into an accepted body
/// leaves a body that scans to the new model and is otherwise unchanged.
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

/// Reads `data` as a configuration file; when it reads, checks the
/// gateway it describes builds or is refused with `GIONG-E4400`.
pub fn config(data: &[u8]) {
    if let Ok(b) = crate::config::from_json(data) {
        if let Err(e) = b.build() {
            assert_eq!(e.kind(), crate::ErrorKind::Config);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn seeds_pass() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds");
        for (target, run) in [
            ("scan", super::scan as fn(&[u8])),
            ("config", super::config),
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

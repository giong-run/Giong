//! Active health checks: while an engine is set aside, or loading its
//! model, the gateway asks its health URL once a second, and lets it back
//! in (and the queue go to it) as soon as it answers, instead of waiting out
//! the set-aside time.
//!
//! An engine that is loading a model is not failing: `llama-server`
//! answers `503 {"error":{"message":"Loading model"}}` while it reads the
//! weights, from `/health` and from the API alike. Requests then wait in the
//! queue for it rather than getting `GIONG-E4402`.

use std::time::Duration;

use crate::config::Engine;

/// How often an engine that is set aside or loading is asked.
pub(crate) const EVERY: Duration = Duration::from_secs(1);
/// How long one check may take.
const TIMEOUT: Duration = Duration::from_secs(2);
/// The longest wait a `Retry-After` may ask for before a request tries
/// again: a longer one is cut to this, as the health check comes first.
pub(crate) const MAX_LOADING_WAIT: Duration = Duration::from_secs(10);

/// What a check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Probe {
    Ready,
    Loading,
    Down,
}

/// Where and how one engine is asked.
#[derive(Debug, Clone)]
pub(crate) struct Check {
    url: String,
    api_key: Option<crate::secret::UpstreamKey>,
    /// Which headers carry the key.
    form: crate::cloud::KeyForm,
    /// Whether the engine wants an `anthropic-version`.
    version: bool,
}

impl Check {
    /// The check of the engine at `base` (its URL without `/v1`): `/health`
    /// for llama.cpp, vLLM and SGLang, `/api/version` for Ollama, and the
    /// model list for the others, which every OpenAI-compatible server and
    /// both providers' own APIs have.
    pub(crate) fn new(
        base: &str,
        engine: Engine,
        api_key: Option<crate::secret::UpstreamKey>,
    ) -> Check {
        let path = match engine {
            Engine::LlamaCpp | Engine::Vllm | Engine::Sglang => "/health",
            Engine::Ollama => "/api/version",
            _ => "/v1/models",
        };
        Check {
            url: format!("{base}{path}"),
            api_key,
            form: crate::cloud::KeyForm::of(engine, path),
            version: crate::cloud::needs_version(engine, path),
        }
    }

    pub(crate) async fn probe(&self) -> Probe {
        let mut req = crate::front::client().get(&self.url).timeout(TIMEOUT);
        if self.version {
            req = req.header("anthropic-version", crate::cloud::ANTHROPIC_VERSION);
        }
        if let Some(key) = &self.api_key {
            req = key.with(|key| self.form.put(req, key));
        }
        match req.send().await {
            Ok(r) if r.is_success() => Probe::Ready,
            Ok(r) if r.status() == 401 => {
                // The key was refused: a key file is read again for the
                // next check, in case it holds a new one by then.
                if let Some(key) = &self.api_key {
                    key.forget();
                }
                Probe::Down
            }
            Ok(r) if is_loading(r.status(), r.header("retry-after"), r.body()) => Probe::Loading,
            _ => Probe::Down,
        }
    }
}

/// Whether an engine's answer says it is loading its model: a `503` that
/// asks to come back later (`Retry-After`) or says "loading" (llama.cpp's
/// `Loading model`, vLLM's and others' wording alike).
pub(crate) fn is_loading(status: u16, retry_after: Option<&str>, body: &[u8]) -> bool {
    status == 503
        && (retry_after.is_some() || body.windows(7).any(|w| w.eq_ignore_ascii_case(b"loading")))
}

/// How long to keep requests off an engine that said it is loading: its
/// `Retry-After` in seconds when it gave one, else one check interval; at
/// most [`MAX_LOADING_WAIT`].
pub(crate) fn loading_wait(retry_after: Option<&str>) -> Duration {
    retry_after
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(EVERY, Duration::from_secs)
        .min(MAX_LOADING_WAIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loading_answers_are_told_from_failures() {
        let llama =
            br#"{"error":{"code":503,"message":"Loading model","type":"unavailable_error"}}"#;
        assert!(is_loading(503, None, llama));
        assert!(is_loading(503, Some("5"), b""));
        assert!(is_loading(503, None, b"model is LOADING, try later"));
        assert!(!is_loading(503, None, b"{\"error\":\"overloaded\"}"));
        assert!(!is_loading(502, None, llama));
        assert!(!is_loading(500, Some("1"), b""));
    }

    #[test]
    fn the_wait_follows_retry_after_within_bounds() {
        assert_eq!(loading_wait(None), EVERY);
        assert_eq!(loading_wait(Some(" 3 ")), Duration::from_secs(3));
        assert_eq!(loading_wait(Some("600")), MAX_LOADING_WAIT);
        // An HTTP date is not worth parsing here: the check comes first.
        assert_eq!(loading_wait(Some("Wed, 21 Oct 2026 07:28:00 GMT")), EVERY);
    }

    #[test]
    fn each_engine_is_asked_where_it_answers() {
        let k = Check::new("http://h:1", Engine::LlamaCpp, None);
        assert_eq!(k.url, "http://h:1/health");
        assert_eq!(
            Check::new("http://h:1", Engine::Ollama, None).url,
            "http://h:1/api/version"
        );
        assert_eq!(
            Check::new(
                "http://h:1",
                Engine::Mlx,
                Some(crate::secret::UpstreamKey::Inline("k".into()))
            )
            .url,
            "http://h:1/v1/models"
        );
        assert_eq!(
            Check::new("http://h:1", Engine::Auto, None).url,
            "http://h:1/v1/models"
        );
    }
}

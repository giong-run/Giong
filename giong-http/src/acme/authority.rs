//! The conversation with the certificate authority: ACME (RFC 8555) with
//! the TLS-ALPN-01 challenge (RFC 8737) and ACME Renewal Information
//! (RFC 9773).

use std::time::{Duration, Instant, SystemTime};

use giong::error::{Code, Error};
use giong::time::sleep;
use giong_json::{json, Map, Value};
use giong_tls::sibling::acme::{base64url, hmac_sha256, sha256, AccountKey};

use super::schedule::{retry_after, rfc3339};
use crate::client::{Client, Response};

/// How long an authority may take over one certificate in all.
const ORDER_LIMIT: Duration = Duration::from_secs(5 * 60);

/// A failed step, and how long the authority wants to be left alone.
#[derive(Debug)]
pub(super) struct Failure {
    pub error: Error,
    pub retry_after: Option<Duration>,
}

pub(super) type Result<T> = std::result::Result<T, Failure>;

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self {
            error,
            retry_after: None,
        }
    }
}

/// `text` from the authority as it goes into a message: one line, not
/// endless.
pub(super) fn quote(text: &str) -> String {
    let plain = |c: char| if c.is_control() { ' ' } else { c };
    let mut out: String = text.chars().take(400).map(plain).collect();
    if out.len() < text.len() {
        out.push_str("...");
    }
    out
}

fn unreachable(message: String) -> Failure {
    Error::new(
        Code::AcmeUnreachable,
        message,
        "check that this machine can open HTTPS connections to the authority (DNS, firewall, \
         proxy, clock); the certificate in use stays in use, and the next attempt comes by \
         itself.",
    )
    .into()
}

pub(super) fn refused(message: String) -> Failure {
    Error::new(
        Code::AcmeRefused,
        message,
        "do what the authority's message says; the next attempt comes by itself. Try a new \
         configuration against the authority's staging server first, which has far higher \
         limits.",
    )
    .into()
}

/// An answer that is not what the protocol says.
fn strange(url: &str, what: &str) -> Failure {
    refused(format!("the authority's answer at {} {what}", quote(url)))
}

/// What an ACME problem document (RFC 8555, 6.7) says, on one line.
fn problem(v: &Value) -> String {
    let kind = v["type"].as_str().unwrap_or("no type given");
    let kind = kind
        .strip_prefix("urn:ietf:params:acme:error:")
        .unwrap_or(kind);
    let mut out = quote(kind);
    if let Some(detail) = v["detail"].as_str() {
        out.push_str(": ");
        out.push_str(&quote(detail));
    }
    for sub in v["subproblems"].as_array().into_iter().flatten().take(5) {
        let name = sub["identifier"]["value"].as_str().unwrap_or("?");
        let detail = sub["detail"].as_str().unwrap_or("no detail");
        out.push_str(&format!(" [{}: {}]", quote(name), quote(detail)));
    }
    out
}

/// Where the authority's resources are (RFC 8555, 7.1.1).
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Directory {
    new_nonce: String,
    new_account: String,
    new_order: String,
    /// Where advice on renewals is, if the authority gives any.
    renewal_info: Option<String>,
    profiles: Option<Vec<String>>,
    external_account: bool,
}

impl Directory {
    fn read(url: &str, v: &Value) -> Result<Self> {
        let link = |key: &str| match v[key].as_str() {
            Some(link) if link.starts_with("https://") => Ok(link.to_owned()),
            _ => Err(refused(format!(
                "{} is not an ACME directory: it has no https URL for {key}",
                quote(url)
            ))),
        };
        Ok(Self {
            new_nonce: link("newNonce")?,
            new_account: link("newAccount")?,
            new_order: link("newOrder")?,
            renewal_info: link("renewalInfo").ok(),
            profiles: v["meta"]["profiles"]
                .as_object()
                .map(|p| p.keys().cloned().collect()),
            external_account: v["meta"]["externalAccountRequired"].as_bool() == Some(true),
        })
    }
}

/// Who asks: what the configuration says of the account.
#[derive(Clone, Debug, Default)]
pub(super) struct Account {
    pub contact: Option<String>,
    /// The key's id and the key, from the authority's own site.
    pub external: Option<(String, Vec<u8>)>,
}

/// What an order goes through that lasts longer than the order.
pub(super) trait Steps {
    /// Answer checks of `name` with `digest` from now on.
    async fn answer(&self, name: &str, digest: [u8; 32]) -> Result<()>;
    /// The order at `url` is about to give a certificate.
    async fn about_to_finish(&self, url: &str) -> Result<()>;
}

/// The authority's advice for one certificate.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Advice {
    pub start: SystemTime,
    pub end: SystemTime,
    pub retry_after: Option<Duration>,
}

/// A session with an authority: its directory, and the account once a
/// request needed it.
pub(super) struct Session<'a> {
    client: &'a Client,
    directory: Directory,
    nonce: Option<String>,
    /// The account's URL.
    account: Option<String>,
}

/// A successful answer to a signed request.
struct Answer {
    location: Option<String>,
    retry_after: Option<Duration>,
    body: Vec<u8>,
}

fn wait_of(response: &Response) -> Option<Duration> {
    retry_after(response.header("retry-after")?, SystemTime::now())
}

fn json_of(url: &str, body: &[u8]) -> Result<Value> {
    giong_json::parse_bytes(body).map_err(|_| strange(url, "is not JSON"))
}

/// The error for a response that is not a success.
fn failure(url: &str, response: &Response) -> Failure {
    let status = response.status();
    let said = match giong_json::parse_bytes(response.body()) {
        Ok(v) if v.is_object() => problem(&v),
        _ => "no reason given".into(),
    };
    let mut failure = if status >= 500 {
        unreachable(format!(
            "the authority could not answer {} (status {status}): {said}",
            quote(url)
        ))
    } else {
        refused(format!(
            "the authority refused {} (status {status}): {said}",
            quote(url)
        ))
    };
    failure.retry_after = wait_of(response);
    failure
}

/// `true` if `response` is a problem of `kind`.
fn is_problem(response: &Response, kind: &str) -> bool {
    !response.is_success()
        && giong_json::parse_bytes(response.body()).is_ok_and(|v| {
            v["type"]
                .as_str()
                .and_then(|t| t.strip_prefix("urn:ietf:params:acme:error:"))
                == Some(kind)
        })
}

impl<'a> Session<'a> {
    pub(super) async fn open(client: &'a Client, directory_url: &str) -> Result<Self> {
        let response = get(client, directory_url).await?;
        let directory = json_of(directory_url, response.body())?;
        Ok(Self {
            client,
            directory: Directory::read(directory_url, &directory)?,
            nonce: None,
            account: None,
        })
    }

    /// When the authority wants the certificate `renewal_id` renewed;
    /// `None` if it gives no advice.
    pub(super) async fn advice(&self, renewal_id: &str) -> Result<Option<Advice>> {
        let Some(base) = &self.directory.renewal_info else {
            return Ok(None);
        };
        let url = format!("{}/{renewal_id}", base.trim_end_matches('/'));
        let response = get(self.client, &url).await?;
        let v = json_of(&url, response.body())?;
        let time = |key: &str| v["suggestedWindow"][key].as_str().and_then(rfc3339);
        match (time("start"), time("end")) {
            (Some(start), Some(end)) if start < end => Ok(Some(Advice {
                start,
                end,
                retry_after: wait_of(&response),
            })),
            _ => Err(strange(&url, "has no window to renew in")),
        }
    }

    async fn nonce(&mut self) -> Result<String> {
        if let Some(nonce) = self.nonce.take() {
            return Ok(nonce);
        }
        let url = &self.directory.new_nonce;
        let response = send(self.client.head(url), url).await?;
        if !response.is_success() {
            return Err(failure(url, &response));
        }
        nonce_of(&response).ok_or_else(|| strange(url, "has no nonce"))
    }

    /// A request signed by the account's key (RFC 8555, 6.2). `payload` is
    /// `None` to read a resource. The response, whatever its status.
    async fn signed(
        &mut self,
        key: &AccountKey,
        url: &str,
        payload: Option<&Value>,
    ) -> Result<Response> {
        if !url.starts_with("https://") {
            return Err(refused(format!(
                "the authority sent a link that is not https: {}",
                quote(url)
            )));
        }
        let payload = payload.map_or(String::new(), |p| base64url(&giong_json::to_vec(p)));
        let mut tries = 0;
        loop {
            let nonce = self.nonce().await?;
            let protected = match &self.account {
                Some(account) => {
                    json!({"alg": "ES256", "kid": account, "nonce": nonce, "url": url})
                }
                None => json!({"alg": "ES256", "jwk": jwk(key), "nonce": nonce, "url": url}),
            };
            let protected = base64url(&giong_json::to_vec(&protected));
            let signature = key
                .sign(format!("{protected}.{payload}").as_bytes())
                .map_err(|e| unreachable(format!("a request could not be signed: {e}")))?;
            let body = json!({
                "protected": protected,
                "payload": payload,
                "signature": base64url(&signature),
            });
            let request = self
                .client
                .post(url)
                .header("content-type", "application/jose+json")
                .body(giong_json::to_vec(&body));
            let response = send(request, url).await?;
            self.nonce = nonce_of(&response);
            tries += 1;
            // Nonces run out, on a busy authority even between two
            // requests: a new one came with the refusal.
            if tries < 5 && is_problem(&response, "badNonce") {
                continue;
            }
            return Ok(response);
        }
    }

    async fn post(
        &mut self,
        key: &AccountKey,
        url: &str,
        payload: Option<&Value>,
    ) -> Result<Answer> {
        let response = self.signed(key, url, payload).await?;
        if !response.is_success() {
            return Err(failure(url, &response));
        }
        Ok(Answer {
            location: response.header("location").map(str::to_owned),
            retry_after: wait_of(&response),
            body: response.into_body(),
        })
    }

    async fn read(&mut self, key: &AccountKey, url: &str) -> Result<(Value, Option<Duration>)> {
        let answer = self.post(key, url, None).await?;
        Ok((json_of(url, &answer.body)?, answer.retry_after))
    }

    /// Opens the account of `key`, or finds it: the authority answers a
    /// second request with the account that exists.
    pub(super) async fn log_in(&mut self, key: &AccountKey, account: &Account) -> Result<()> {
        if self.account.is_some() {
            return Ok(());
        }
        let url = self.directory.new_account.clone();
        let mut request = Map::new();
        request.insert("termsOfServiceAgreed", Value::from(true));
        if let Some(contact) = &account.contact {
            request.insert("contact", json!([format!("mailto:{contact}")]));
        }
        match &account.external {
            Some((id, secret)) => {
                let protected = json!({"alg": "HS256", "kid": id, "url": url});
                let protected = base64url(&giong_json::to_vec(&protected));
                let payload = base64url(key.jwk().as_bytes());
                let mac = hmac_sha256(secret, format!("{protected}.{payload}").as_bytes());
                request.insert(
                    "externalAccountBinding",
                    json!({
                        "protected": protected,
                        "payload": payload,
                        "signature": base64url(&mac),
                    }),
                );
            }
            None if self.directory.external_account => {
                return Err(refused(
                    "this authority opens an account only for a customer it knows: give the key \
                     id and the HMAC key from its site to Acme::external_account"
                        .into(),
                ));
            }
            None => {}
        }
        let answer = self.post(key, &url, Some(&Value::Object(request))).await?;
        self.account = Some(
            answer
                .location
                .ok_or_else(|| strange(&url, "has no account URL"))?,
        );
        Ok(())
    }

    /// Refuses a profile the authority does not have, with the list of
    /// those it has.
    fn check_profile(&self, profile: Option<&str>) -> Result<()> {
        let Some(profile) = profile else {
            return Ok(());
        };
        match &self.directory.profiles {
            Some(profiles) if profiles.iter().any(|p| p == profile) => Ok(()),
            Some(profiles) => Err(refused(format!(
                "the authority has no profile {profile:?}; it has {}",
                quote(&profiles.join(", "))
            ))),
            None => Err(refused(format!(
                "the authority has no profiles, so none named {profile:?}"
            ))),
        }
    }

    /// Orders a certificate for `names` with the request `csr`: the chain,
    /// in PEM.
    pub(super) async fn order(
        &mut self,
        key: &AccountKey,
        names: &[String],
        profile: Option<&str>,
        replaces: Option<&str>,
        csr: &[u8],
        steps: &impl Steps,
    ) -> Result<Vec<u8>> {
        self.check_profile(profile)?;
        let started = Instant::now();
        let new_order = self.directory.new_order.clone();
        let identifiers: Vec<Value> = names
            .iter()
            .map(|name| json!({"type": "dns", "value": name}))
            .collect();
        let mut request = Map::new();
        request.insert("identifiers", Value::Array(identifiers));
        if let Some(profile) = profile {
            request.insert("profile", Value::from(profile));
        }
        if let (Some(id), true) = (replaces, self.directory.renewal_info.is_some()) {
            request.insert("replaces", Value::from(id));
        }
        let mut response = self
            .signed(key, &new_order, Some(&Value::Object(request.clone())))
            .await?;
        // Someone else has renewed this certificate, or the authority no
        // longer knows it. The order stands without the link to it.
        if !response.is_success()
            && request.remove("replaces").is_some()
            && !is_problem(&response, "rateLimited")
        {
            response = self
                .signed(key, &new_order, Some(&Value::Object(request)))
                .await?;
        }
        if !response.is_success() {
            return Err(failure(&new_order, &response));
        }
        let url = response
            .header("location")
            .ok_or_else(|| strange(&new_order, "has no order URL"))?
            .to_owned();
        let order = json_of(&url, response.body())?;

        let links = order["authorizations"].as_array();
        let links = links.ok_or_else(|| strange(&url, "has no authorizations"))?;
        let mut open = Vec::new();
        for link in links {
            let link = link
                .as_str()
                .ok_or_else(|| strange(&url, "has an authorization that is no URL"))?;
            if let Some(name) = self.start_check(key, link, steps).await? {
                open.push((link.to_owned(), name));
            }
        }
        for (link, name) in &open {
            self.wait_for_check(key, link, name, started).await?;
        }

        let order = self
            .wait_for_order(key, &url, &["ready", "processing", "valid"], started)
            .await?;
        steps.about_to_finish(&url).await?;
        if order["status"] == "ready" {
            let finalize = order["finalize"].as_str();
            let finalize = finalize.ok_or_else(|| strange(&url, "has no finalize URL"))?;
            self.post(key, finalize, Some(&json!({"csr": base64url(csr)})))
                .await?;
        }
        self.collect(key, &url, started).await
    }

    /// The certificate of an order that another process, or an earlier
    /// life of this one, sent its request for. `None` if there is none to
    /// come.
    pub(super) async fn resume(&mut self, key: &AccountKey, url: &str) -> Result<Option<Vec<u8>>> {
        let response = self.signed(key, url, None).await?;
        if response.status() >= 500 {
            return Err(failure(url, &response));
        }
        if !response.is_success() {
            return Ok(None);
        }
        let status = json_of(url, response.body())?["status"].take();
        if status != "processing" && status != "valid" {
            return Ok(None);
        }
        self.collect(key, url, Instant::now()).await.map(Some)
    }

    /// Waits until the certificate is issued, and fetches it.
    async fn collect(&mut self, key: &AccountKey, url: &str, started: Instant) -> Result<Vec<u8>> {
        let order = self.wait_for_order(key, url, &["valid"], started).await?;
        let link = order["certificate"].as_str();
        let link = link.ok_or_else(|| strange(url, "has no certificate URL"))?;
        Ok(self.post(key, link, None).await?.body)
    }

    /// Asks the authority to check the name of the authorization at `url`,
    /// once its answer is in place. `None` if it has checked the name not
    /// long ago and takes its word.
    async fn start_check(
        &mut self,
        key: &AccountKey,
        url: &str,
        steps: &impl Steps,
    ) -> Result<Option<String>> {
        let (authorization, _) = self.read(key, url).await?;
        if authorization["status"] == "valid" {
            return Ok(None);
        }
        let name = authorization["identifier"]["value"].as_str();
        let name = name
            .ok_or_else(|| strange(url, "has no name"))?
            .to_ascii_lowercase();
        let challenges = authorization["challenges"].as_array();
        let challenge = challenges
            .into_iter()
            .flatten()
            .find(|c| c["type"] == "tls-alpn-01")
            .ok_or_else(|| {
                refused(format!(
                    "the authority does not offer to check {} by TLS-ALPN-01, the one kind of \
                     check this client answers",
                    quote(&name)
                ))
            })?;
        let base64url_only = |t: &&str| {
            t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        };
        let token = challenge["token"].as_str().filter(base64url_only);
        let token = token.ok_or_else(|| strange(url, "has no usable token"))?;
        let link = challenge["url"].as_str();
        let link = link.ok_or_else(|| strange(url, "has a challenge without a URL"))?;
        let digest = sha256(format!("{token}.{}", key.thumbprint()).as_bytes());
        steps.answer(&name, digest).await?;
        self.post(key, link, Some(&json!({}))).await?;
        Ok(Some(name))
    }

    async fn wait_for_check(
        &mut self,
        key: &AccountKey,
        url: &str,
        name: &str,
        started: Instant,
    ) -> Result<()> {
        let mut tries = 0;
        loop {
            let (authorization, wait) = self.read(key, url).await?;
            match authorization["status"].as_str() {
                Some("valid") => return Ok(()),
                Some("pending" | "processing") => pause(&mut tries, wait, started).await?,
                _ => {
                    let challenges = authorization["challenges"].as_array();
                    let error = challenges
                        .into_iter()
                        .flatten()
                        .map(|c| &c["error"])
                        .find(|e| !e.is_null());
                    return Err(Error::new(
                        Code::AcmeNotValidated,
                        format!(
                            "the authority could not see that this server answers for {}: {}",
                            quote(name),
                            error.map_or("no reason given".into(), problem),
                        ),
                        "point every address record of the name (A and AAAA) at this server, and \
                         let port 443 reach it as raw TCP: a proxy or CDN that ends TLS in front \
                         of it answers the check in its place.",
                    )
                    .into());
                }
            }
        }
    }

    /// Waits until the order's status is one of `wanted`.
    async fn wait_for_order(
        &mut self,
        key: &AccountKey,
        url: &str,
        wanted: &[&str],
        started: Instant,
    ) -> Result<Value> {
        let mut tries = 0;
        loop {
            let (order, wait) = self.read(key, url).await?;
            let status = order["status"].as_str().unwrap_or_default();
            if wanted.contains(&status) {
                return Ok(order);
            }
            if !matches!(status, "pending" | "ready" | "processing") {
                return Err(refused(format!(
                    "the authority ended the order: {}",
                    problem(&order["error"])
                )));
            }
            pause(&mut tries, wait, started).await?;
        }
    }
}

/// Waits before asking again: as long as the authority says, or one second
/// and then more.
async fn pause(tries: &mut u32, asked: Option<Duration>, started: Instant) -> Result<()> {
    if started.elapsed() > ORDER_LIMIT {
        return Err(unreachable(format!(
            "the authority did not finish the order in {} minutes",
            ORDER_LIMIT.as_secs() / 60
        )));
    }
    *tries += 1;
    let wait = asked.unwrap_or(Duration::from_secs(u64::from(*tries)));
    sleep(wait.clamp(Duration::from_secs(1), Duration::from_secs(10))).await;
    Ok(())
}

fn jwk(key: &AccountKey) -> Value {
    giong_json::parse(&key.jwk()).unwrap_or(Value::Null)
}

fn nonce_of(response: &Response) -> Option<String> {
    response.header("replay-nonce").map(str::to_owned)
}

async fn send(request: crate::client::RequestBuilder, url: &str) -> Result<Response> {
    request.send().await.map_err(|e| {
        unreachable(format!(
            "the authority cannot be reached at {}: {e}",
            quote(url)
        ))
    })
}

async fn get(client: &Client, url: &str) -> Result<Response> {
    let response = send(client.get(url), url).await?;
    if response.is_success() {
        Ok(response)
    } else {
        Err(failure(url, &response))
    }
}

/// Reads any bytes as each thing an authority sends (see the fuzz target
/// `acme`).
#[cfg(any(test, fuzzing))]
pub fn check_answer(data: &[u8]) {
    if let Ok(v) = giong_json::parse_bytes(data) {
        let said = problem(&v);
        assert!(!said.contains(char::is_control) && said.chars().count() < 6 * 900);
        if let Ok(directory) = Directory::read("https://localhost/", &v) {
            assert!(directory.new_order.starts_with("https://"));
        }
    }
    let text = String::from_utf8_lossy(data);
    let _ = (retry_after(&text, SystemTime::now()), rfc3339(&text));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_an_authority_says_becomes_one_line() {
        let v = json!({
            "type": "urn:ietf:params:acme:error:compound",
            "detail": "several\nproblems",
            "subproblems": [
                {"identifier": {"type": "dns", "value": "a.example"}, "detail": "no address"},
                {"identifier": 7},
            ],
        });
        assert_eq!(
            problem(&v),
            "compound: several problems [a.example: no address] [?: no detail]"
        );
        assert_eq!(problem(&Value::Null), "no type given");
        assert_eq!(quote(&"é".repeat(500)).chars().count(), 403);
    }

    #[test]
    fn a_directory_has_https_links() {
        let good = json!({"newNonce": "https://a/1", "newAccount": "https://a/2",
            "newOrder": "https://a/3", "renewalInfo": "http://a/4"});
        let directory = Directory::read("https://a/", &good).unwrap();
        // Advice over plain HTTP is no advice.
        assert_eq!(directory.renewal_info, None);
        let mut bad = good.clone();
        bad["newOrder"] = json!("http://a/3");
        let error = Directory::read("https://a/", &bad).unwrap_err().error;
        assert_eq!(error.code(), Code::AcmeRefused);
        // What the fuzz target starts from.
        for answer in [
            good.to_string().as_str(),
            r#"{"type": "urn:ietf:params:acme:error:compound", "detail": "no\n",
                "subproblems": [{"identifier": {"value": "example.com"}, "detail": "caa"}]}"#,
            "2026-12-24T07:00:00.5+07:00",
            "Sun, 06 Nov 1994 08:49:37 GMT",
        ] {
            check_answer(answer.as_bytes());
        }
    }
}

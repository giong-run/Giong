//! Opening a WebSocket from the client (RFC 6455, section 4.1): the
//! upgrade request over a connection of its own, and the checks of the
//! server's `101`.

use super::conn::{Conn, Stream};
use super::head::parse_head;
use super::url::Url;
use super::{Client, Error, ErrorKind};
use crate::parse::find_head_end;
use crate::websocket::{self, Compression, Config, WebSocket};

/// A WebSocket to open: see [`Client::websocket`].
#[must_use = "a WebSocketBuilder does nothing until `connect` is awaited"]
pub struct WebSocketBuilder {
    client: Client,
    url: String,
    headers: Vec<(String, String)>,
    config: Config,
}

impl Client {
    /// Opens a WebSocket to `url` (`ws://` or `wss://`; `http://` and
    /// `https://` are taken too) once [`connect`](WebSocketBuilder::connect)
    /// is awaited.
    ///
    /// The connection is a new one, not from the pool, over HTTP/1.1 (TLS
    /// offers only `http/1.1` through ALPN), with the client's TLS settings,
    /// connect timeout and head size limit. If the client has a proxy (the
    /// one for `http` URLs counts for `ws://`, the one for `https` URLs for
    /// `wss://`), the connection is a `CONNECT` tunnel through it.
    ///
    /// ```no_run
    /// # async fn f() -> Result<(), Box<dyn std::error::Error>> {
    /// use giong_http::client::Client;
    ///
    /// let client = Client::new();
    /// let ws = client
    ///     .websocket("wss://example.com/live")
    ///     .header("Authorization", "Bearer secret")
    ///     .connect()
    ///     .await?;
    /// ws.send("hello").await?;
    /// while let Ok(Some(msg)) = ws.recv().await {
    ///     println!("{msg:?}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn websocket(&self, url: &str) -> WebSocketBuilder {
        WebSocketBuilder {
            client: self.clone(),
            url: url.to_owned(),
            headers: Vec::new(),
            config: Config::new(),
        }
    }
}

impl WebSocketBuilder {
    /// Adds a header to the upgrade request (a token, a cookie). The
    /// headers of the handshake itself are giong's.
    pub fn header(mut self, name: &str, value: impl AsRef<str>) -> Self {
        self.headers
            .push((name.to_owned(), value.as_ref().to_owned()));
        self
    }

    /// The connection's settings: message size limit, idle timeout, the
    /// subprotocols offered (best first) and whether to offer
    /// permessage-deflate ([`Compression::Shared`] offers it without our
    /// window kept, [`Compression::Dedicated`] with it).
    pub fn config(mut self, config: Config) -> Self {
        self.config = config;
        self
    }

    /// Sends the upgrade request and checks the answer.
    ///
    /// Cancel safe: a dropped future closes the connection it was opening,
    /// and leaves nothing behind.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::WebSocket`] (`GIONG-E1134`) if the server answers with
    /// anything but a valid `101` (the status, when there is one, is in
    /// [`Error::status`]); [`ErrorKind::Request`] for a URL that is not a
    /// WebSocket's; the errors of connecting, as for a request.
    pub async fn connect(self) -> Result<WebSocket, Error> {
        let WebSocketBuilder {
            client,
            url,
            headers,
            config,
        } = self;
        let http_url = to_http(&url)?;
        let url = Url::parse(&http_url).map_err(Error::request)?;
        for (name, value) in &headers {
            if !crate::parse::is_token_str(name.as_bytes())
                || !crate::parse::is_field_value(value.as_bytes())
            {
                return Err(Error::request(format!(
                    "the header {name:?} cannot be sent: its name is not a token or its value has \
                     a line break"
                )));
            }
        }
        let route = client.route(&url);
        super::granted(&route)?;
        let tls = if url.https {
            Some(client.tls()?.alpn(&[b"http/1.1"]))
        } else {
            None
        };
        let cfg = &client.shared.config;
        // Through a proxy always in a tunnel (RFC 6455, section 4.1): sent to
        // the proxy, an upgrade would be one of the connection to the proxy.
        let conn = Conn::open(&route, tls.as_ref(), cfg, true, || ()).await?;
        let stream = conn.into_stream();
        let (key, accept) = websocket::client_key();

        let mut req = String::with_capacity(256);
        req.push_str("GET ");
        req.push_str(&url.target);
        req.push_str(" HTTP/1.1\r\nHost: ");
        req.push_str(&url.host_header());
        req.push_str(
            "\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: ",
        );
        req.push_str(&key);
        req.push_str("\r\n");
        let offered = config.offered_protocols();
        if !offered.is_empty() {
            req.push_str("Sec-WebSocket-Protocol: ");
            req.push_str(&offered.join(", "));
            req.push_str("\r\n");
        }
        match config.compression_mode() {
            Compression::Shared => req.push_str(
                "Sec-WebSocket-Extensions: permessage-deflate; client_no_context_takeover; \
                 client_max_window_bits\r\n",
            ),
            Compression::Dedicated => req.push_str(
                "Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\n",
            ),
            _ => {}
        }
        if !headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case("user-agent"))
        {
            req.push_str("User-Agent: ");
            req.push_str(&cfg.user_agent);
            req.push_str("\r\n");
        }
        for (name, value) in &headers {
            req.push_str(name);
            req.push_str(": ");
            req.push_str(value);
            req.push_str("\r\n");
        }
        req.push_str("\r\n");

        let exchange = async {
            stream.write_all(req.into_bytes()).await.map_err(|e| {
                Error::io(
                    ErrorKind::Connect,
                    format!("sending the upgrade request to {} failed", url.text()),
                    e,
                )
            })?;
            read_head(&stream, cfg.max_head_size, &url).await
        };
        let buf = match giong::time::timeout(cfg.timeout, exchange).await {
            Ok(r) => r?,
            Err(_) => {
                return Err(Error::new(
                    ErrorKind::Timeout,
                    format!(
                        "{} did not answer the WebSocket upgrade within the client's timeout",
                        url.text()
                    ),
                ))
            }
        };
        let end = find_head_end(&buf, 0).expect("read_head stops at the end of the head");
        let head = parse_head(&buf[..end]).map_err(|why| refused(&url, None, &why))?;
        let field = |name: &str| {
            head.fields
                .iter()
                .filter(|(n, _)| buf[n.clone()].eq_ignore_ascii_case(name.as_bytes()))
                .map(|(_, v)| &buf[v.clone()])
                .collect::<Vec<&[u8]>>()
        };
        if head.status != 101 {
            return Err(refused(
                &url,
                Some(head.status),
                &format!("the server answered {} instead of 101", head.status),
            ));
        }
        let has = |name: &str, token: &str| {
            field(name).iter().any(|v| {
                v.split(|&b| b == b',')
                    .any(|t| t.trim_ascii().eq_ignore_ascii_case(token.as_bytes()))
            })
        };
        if !has("upgrade", "websocket") || !has("connection", "upgrade") {
            return Err(refused(
                &url,
                Some(101),
                "the 101 lacks `Upgrade: websocket` or `Connection: Upgrade`",
            ));
        }
        if field("sec-websocket-accept")
            .first()
            .map(|v| v.trim_ascii())
            != Some(accept.as_bytes())
        {
            return Err(refused(
                &url,
                Some(101),
                "the 101's Sec-WebSocket-Accept does not match the key sent",
            ));
        }
        let protocol = match field("sec-websocket-protocol").first() {
            None => None,
            Some(p) => {
                let p = std::str::from_utf8(p.trim_ascii()).unwrap_or("");
                if !offered.iter().any(|o| o == p) {
                    return Err(refused(
                        &url,
                        Some(101),
                        "the server chose a subprotocol that was not offered",
                    ));
                }
                Some(p.to_owned())
            }
        };
        let deflate = match websocket::client_deflate(
            field("sec-websocket-extensions").into_iter(),
            config.compression_mode(),
        ) {
            Ok(d) => d,
            Err(why) => return Err(refused(&url, Some(101), why)),
        };
        let io = match stream {
            Stream::Tcp(tcp) => websocket::Io::Tcp(tcp),
            Stream::Tls(tls) => websocket::Io::Tls(tls),
        };
        let input = buf[end..].to_vec();
        Ok(websocket::open_client(
            io, &config, protocol, deflate, input,
        ))
    }
}

/// The URL with `ws` as `http` and `wss` as `https`.
fn to_http(url: &str) -> Result<String, Error> {
    let lower = url
        .get(..6)
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if lower.starts_with("wss://") {
        Ok(format!("https://{}", &url[6..]))
    } else if lower.starts_with("ws://") {
        Ok(format!("http://{}", &url[5..]))
    } else if lower.starts_with("http:/") || lower.starts_with("https:") {
        Ok(url.to_owned())
    } else {
        Err(Error::request(format!(
            "{url:?} is not a WebSocket URL: start it with ws:// or wss://"
        )))
    }
}

fn refused(url: &Url, status: Option<u16>, why: &str) -> Error {
    let mut e = Error::new(
        ErrorKind::WebSocket,
        format!("{} refused the WebSocket upgrade: {why}", url.text()),
    );
    if let Some(status) = status {
        e = e.with_status(status);
    }
    e
}

/// Reads up to the end of the response head (and what came with it).
async fn read_head(stream: &Stream, max: usize, url: &Url) -> Result<Vec<u8>, Error> {
    let mut buf = Vec::new();
    loop {
        let chunk = stream.recv().await.map_err(|e| {
            Error::io(
                ErrorKind::Closed,
                format!("reading {}'s answer to the upgrade failed", url.text()),
                e,
            )
        })?;
        if chunk.is_empty() {
            return Err(Error::new(
                ErrorKind::Closed,
                format!(
                    "{} closed the connection before answering the upgrade",
                    url.text()
                ),
            ));
        }
        let from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk);
        if find_head_end(&buf, from).is_some() {
            return Ok(buf);
        }
        if buf.len() > max {
            return Err(Error::new(
                ErrorKind::TooLarge,
                format!(
                    "{}'s answer to the upgrade has a head over max_head_size",
                    url.text()
                ),
            ));
        }
    }
}

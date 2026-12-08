//! `Req::multipart`: forms and uploads, from a body received whole (through
//! `App::handle`) and from a streaming route over real TCP.

use giong::net::TcpListener;
use giong_http::client::Client;
use giong_web::multipart::MultipartLimits;
use giong_web::{App, Error, Req, Request, Response, Router, Server};

const B: &str = "XyZ-boundary-42";

/// A form: each part `(name, file name, data)`.
fn form(parts: &[(&str, Option<&str>, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, file, data) in parts {
        out.extend_from_slice(format!("--{B}\r\n").as_bytes());
        let disposition = match file {
            Some(f) => format!("form-data; name=\"{name}\"; filename=\"{f}\""),
            None => format!("form-data; name=\"{name}\""),
        };
        out.extend_from_slice(format!("Content-Disposition: {disposition}\r\n").as_bytes());
        if file.is_some() {
            out.extend_from_slice(b"Content-Type: image/png\r\n");
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(data);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{B}--\r\n").as_bytes());
    out
}

/// Lists every part: `name[:file name]=bytes(first bytes)` per line.
async fn describe(req: Req) -> Result<Response, Error> {
    let mut form = req.multipart()?;
    let mut out = String::new();
    while let Some(mut field) = form.next_field().await? {
        let label = match field.file_name() {
            Some(f) => format!("{}:{}", field.name(), f),
            None => field.name().to_owned(),
        };
        let mut data = Vec::new();
        while let Some(piece) = field.chunk().await? {
            data.extend_from_slice(&piece);
        }
        out.push_str(&format!(
            "{label}={} {:?}\n",
            data.len(),
            String::from_utf8_lossy(&data[..data.len().min(8)])
        ));
    }
    Ok(Response::text(out))
}

/// Reads the field `keep` as text and skips every other part unread.
async fn pick(req: Req) -> Result<Response, Error> {
    let mut form = req.multipart_with(MultipartLimits::new().max_field_bytes(16))?;
    while let Some(field) = form.next_field().await? {
        if field.name() == "keep" {
            let text = field.text().await?;
            return Ok(Response::text(text));
        }
    }
    Ok(Response::text("none"))
}

fn app() -> App {
    Router::new()
        .post("/describe", describe)
        .post("/pick", pick)
        .nest(
            "/stream",
            Router::new()
                .post("/describe", describe)
                .stream_bodies(64 << 20),
        )
        .build(())
}

fn post(app: &App, path: &str, content_type: &str, body: &[u8]) -> Response {
    let mut raw = format!(
        "POST {path} HTTP/1.1\r\nHost: t\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    raw.extend_from_slice(body);
    let req = Request::from_bytes(&raw).unwrap();
    giong::block_on(app.handle(req))
}

fn text(resp: &Response) -> String {
    String::from_utf8_lossy(resp.body_bytes()).into_owned()
}

fn code(resp: &Response) -> String {
    let body = text(resp);
    body.split("\"code\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or("")
        .to_owned()
}

fn content_type() -> String {
    format!("multipart/form-data; boundary={B}")
}

#[test]
fn fields_and_files_are_read_from_a_body_received_whole() {
    let png = [
        0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 0, 0, 0, 13,
    ];
    let body = form(&[
        ("title", None, b"holiday"),
        ("photo", Some("../../beach.png"), &png),
        ("note", None, b""),
    ]);
    let resp = post(&app(), "/describe", &content_type(), &body);
    assert_eq!(resp.status(), 200, "{}", text(&resp));
    assert_eq!(
        text(&resp),
        "title=7 \"holiday\"\nphoto:beach.png=12 \"\u{fffd}PNG\\r\\n\\u{1a}\\n\"\nnote=0 \"\"\n"
    );
}

#[test]
fn parts_left_unread_are_skipped() {
    let body = form(&[
        ("skip", Some("big.bin"), &[7u8; 100_000]),
        ("keep", None, b"found it"),
    ]);
    let resp = post(&app(), "/pick", &content_type(), &body);
    assert_eq!(resp.status(), 200, "{}", text(&resp));
    assert_eq!(text(&resp), "found it");
}

#[test]
fn bad_forms_are_answered_with_their_codes() {
    let app = app();
    // Not a form at all.
    let resp = post(&app, "/describe", "application/json", b"{}");
    assert_eq!((resp.status(), code(&resp).as_str()), (415, "GIONG-E1208"));
    // No boundary.
    let resp = post(&app, "/describe", "multipart/form-data", b"");
    assert_eq!((resp.status(), code(&resp).as_str()), (400, "GIONG-E1214"));
    // Cut short.
    let mut body = form(&[("a", None, b"1")]);
    body.truncate(body.len() - 10);
    let resp = post(&app, "/describe", &content_type(), &body);
    assert_eq!((resp.status(), code(&resp).as_str()), (400, "GIONG-E1214"));
    // A field past the route's limit of 16 bytes.
    let body = form(&[("keep", None, &[b'a'; 17])]);
    let resp = post(&app, "/pick", &content_type(), &body);
    assert_eq!((resp.status(), code(&resp).as_str()), (413, "GIONG-E1215"));
    // Not UTF-8 where text was asked for.
    let body = form(&[("keep", None, b"\xff\xfe")]);
    let resp = post(&app, "/pick", &content_type(), &body);
    assert_eq!((resp.status(), code(&resp).as_str()), (400, "GIONG-E1214"));
}

#[test]
fn a_streaming_route_reads_an_upload_as_it_arrives() {
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // The server's own limit is far below the upload: only the
        // streaming route's applies.
        giong::spawn(async move {
            Server::new()
                .max_body_size(4096)
                .serve(listener, app())
                .await
        });
        let file: Vec<u8> = (0..5_000_000u32).map(|i| (i * 31 % 253) as u8).collect();
        let body = form(&[("name", None, b"big"), ("file", Some("big.bin"), &file)]);
        let resp = Client::new()
            .post(&format!("http://{addr}/stream/describe"))
            .header("Content-Type", content_type())
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let got = resp.text().unwrap();
        assert!(
            got.starts_with("name=3 \"big\"\nfile:big.bin=5000000 "),
            "{got}"
        );
    });
}

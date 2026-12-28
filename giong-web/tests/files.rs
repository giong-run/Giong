//! Static files through an app and a socket: whole files, ranges,
//! conditions, and what must never be sent.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use giong::net::{TcpListener, TcpStream};
use giong_web::files::{self, Dir};
use giong_web::middleware::{Compression, Logger};
use giong_web::{Error, Req, Response, Router, Server, Sink};

/// A directory of its own for each test, removed at the end.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let name = format!("giong-web-files-{tag}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, data: impl AsRef<[u8]>) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn date(&self, name: &str, secs: u64) {
        let file = fs::File::options()
            .write(true)
            .open(self.0.join(name))
            .unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    }

    fn dir(&self, name: &str) -> Dir {
        Dir::new(self.0.join(name))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Answer {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Answer {
    fn get(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |v| v)
    }

    fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }
}

fn serve(router: Router<()>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let quiet = Logger::new(Sink::Custom(std::rc::Rc::new(|_| {})));
    let app = router.layer(quiet).build(());
    giong::spawn(async move { Server::new().serve(listener, app).await });
    addr
}

/// The answer to one request, its path sent as it is written here.
async fn ask(addr: &str, method: &str, path: &str, headers: &[(&str, &str)]) -> Answer {
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n");
    for (name, value) in headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    req.push_str("\r\n");
    let stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(req.into_bytes()).await.0.unwrap();
    let mut got = Vec::new();
    loop {
        let chunk = stream.recv().await.unwrap();
        if chunk.is_empty() {
            break;
        }
        got.extend_from_slice(&chunk);
    }
    let end = got.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = std::str::from_utf8(&got[..end]).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap()[9..12].parse().unwrap();
    let headers = lines
        .map(|line| line.split_once(": ").unwrap())
        .map(|(name, value)| (name.to_ascii_lowercase(), value.to_string()))
        .collect();
    Answer {
        status,
        headers,
        body: got[end + 4..].to_vec(),
    }
}

async fn get(addr: &str, path: &str) -> Answer {
    ask(addr, "GET", path, &[]).await
}

/// Bytes that tell where they are.
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i / 251 + i % 251) as u8).collect()
}

/// Sun, 06 Nov 1994 08:49:37 GMT
const DATE: u64 = 784_111_777;

#[test]
fn a_directory_is_served() {
    giong::block_on(async {
        let tmp = Scratch::new("dir");
        tmp.write("site.css", "body{}");
        tmp.write("empty.txt", "");
        tmp.write("img/a b.png", "png");
        tmp.write("big.bin", pattern(1_000_000));
        tmp.write("docs/index.html", "<p>docs");
        tmp.date("site.css", DATE);
        let addr = serve(Router::new().get("/a/{*path}", tmp.dir("").route()));

        let css = get(&addr, "/a/site.css").await;
        assert_eq!((css.status, css.text()), (200, "body{}"));
        assert_eq!(css.get("content-type"), "text/css; charset=utf-8");
        assert_eq!(css.get("content-length"), "6");
        assert_eq!(css.get("accept-ranges"), "bytes");
        assert_eq!(css.get("cache-control"), "no-cache");
        assert_eq!(css.get("x-content-type-options"), "nosniff");
        assert_eq!(css.get("last-modified"), "Sun, 06 Nov 1994 08:49:37 GMT");
        assert!(css.get("etag").starts_with('"'), "{}", css.get("etag"));

        // Either side of what is read into memory.
        assert_eq!(get(&addr, "/a/big.bin").await.body, pattern(1_000_000));
        assert_eq!(get(&addr, "/a/img/a%20b.png").await.text(), "png");
        let empty = get(&addr, "/a/empty.txt").await;
        assert_eq!((empty.status, empty.get("content-length")), (200, "0"));

        // HEAD: the same head, no body.
        for path in ["/a/site.css", "/a/big.bin"] {
            let whole = get(&addr, path).await;
            let head = ask(&addr, "HEAD", path, &[("Range", "bytes=0-1")]).await;
            assert_eq!((head.status, head.body.len()), (200, 0));
            for name in ["content-length", "etag", "last-modified", "content-type"] {
                assert_eq!(head.get(name), whole.get(name), "{path} {name}");
            }
        }

        // A directory: its page, at the path its links are relative to.
        assert_eq!(get(&addr, "/a/docs/").await.text(), "<p>docs");
        let there = get(&addr, "/a/docs?x=1").await;
        assert_eq!((there.status, there.get("location")), (307, "./docs/?x=1"));
        // One without a page is not listed.
        assert_eq!(get(&addr, "/a/img/").await.status, 404);

        let missing = get(&addr, "/a/none.css").await;
        assert_eq!(missing.status, 404);
        assert!(missing.text().contains("GIONG-E1222"), "{}", missing.text());
        // A file is no directory, and a name can be too long.
        assert_eq!(get(&addr, "/a/site.css/x").await.status, 404);
        let long = format!("/a/{}", "x".repeat(300));
        assert_eq!(get(&addr, &long).await.status, 404);
    });
}

#[test]
fn what_is_outside_or_hidden_is_never_sent() {
    giong::block_on(async {
        let tmp = Scratch::new("outside");
        tmp.write("secret.txt", "secret");
        tmp.write("public/a.txt", "a");
        tmp.write("public/.env", "secret");
        tmp.write("public/.git/config", "secret");
        tmp.write("public/.well-known/security.txt", "contact");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("../secret.txt", tmp.0.join("public/link")).unwrap();
            std::os::unix::fs::symlink("..", tmp.0.join("public/up")).unwrap();
        }
        let public = tmp.dir("public");
        // A handler that hands a path on without the checks of `Req::param`.
        let by_hand = std::rc::Rc::new(tmp.dir("public"));
        let query = move |req: Req| {
            let dir = by_hand.clone();
            async move {
                let path = req.query_param::<String>("p")?.unwrap_or_default();
                dir.send(&req, &path).await
            }
        };
        let all = tmp.dir("public").hidden(true).route();
        let addr = serve(
            Router::new()
                .get("/a/{*path}", public.route())
                .get("/all/{*path}", all)
                .get("/q", query),
        );

        for path in [
            "../secret.txt",
            "%2e%2e/secret.txt",
            "..%2fsecret.txt",
            "x/../../secret.txt",
            "/etc/passwd",
            "%2fetc/passwd",
            ".env",
            "%2eenv",
            ".git/config",
            ".git/",
            ".git",
            ".well-known/../.env",
            "link",
            "up/secret.txt",
            "up/",
            "a.txt%00.html",
            "..%5csecret.txt",
            "GIT~1/config",
            ".env%20",
            ".env::$DATA",
        ] {
            for url in [format!("/a/{path}"), format!("/q?p={path}")] {
                let answer = get(&addr, &url).await;
                assert!((400..500).contains(&answer.status), "{url}");
            }
        }
        assert_eq!(get(&addr, "/q?p=a.txt").await.text(), "a");
        assert_eq!(get(&addr, "/q?p=").await.status, 404);
        let known = get(&addr, "/a/.well-known/security.txt").await;
        assert_eq!(known.text(), "contact");
        assert_eq!(get(&addr, "/all/.env").await.text(), "secret");
        #[cfg(unix)]
        assert_eq!(get(&addr, "/all/link").await.status, 404);
    });
}

#[test]
fn a_broken_download_goes_on() {
    giong::block_on(async {
        let tmp = Scratch::new("range");
        let data = pattern(200_000);
        tmp.write("v.mp4", &data);
        let addr = serve(Router::new().get("/{*path}", tmp.dir("").route()));
        let range = |range: &'static str, more: Option<(&'static str, String)>| {
            let addr = addr.clone();
            async move {
                let mut headers = vec![("Range", range)];
                if let Some((name, value)) = &more {
                    headers.push((name, value));
                }
                ask(&addr, "GET", "/v.mp4", &headers).await
            }
        };

        // Small ones are read, large ones sent by the kernel.
        for (asked, from, to) in [
            ("bytes=0-0", 0, 1),
            ("bytes=100000-100999", 100_000, 101_000),
            ("bytes=100-150000", 100, 150_001),
            ("bytes=1000-", 1000, 200_000),
            ("bytes=-500", 199_500, 200_000),
            ("bytes=199999-300000", 199_999, 200_000),
        ] {
            let part = range(asked, None).await;
            assert_eq!(part.status, 206, "{asked}");
            assert_eq!(
                part.get("content-range"),
                format!("bytes {from}-{}/200000", to - 1)
            );
            assert_eq!(part.get("content-type"), "video/mp4");
            assert!(part.body == data[from..to], "{asked}");
        }
        let past = range("bytes=200000-", None).await;
        assert_eq!(past.status, 416);
        assert_eq!(past.get("content-range"), "bytes */200000");
        assert!(past.text().contains("GIONG-E1223"));
        assert_eq!(range("bytes=0-1,5-6", None).await.status, 200);

        // Only of the version the client has the start of.
        let whole = get(&addr, "/v.mp4").await;
        let (etag, date) = (whole.get("etag"), whole.get("last-modified"));
        for (held, status) in [
            (etag.to_string(), 206),
            // Two versions can share a date.
            (date.to_string(), 200),
            (format!("W/{etag}"), 200),
            ("\"other\"".to_string(), 200),
            ("Sun, 06 Nov 1994 08:49:37 GMT".to_string(), 200),
        ] {
            let what = held.clone();
            let part = range("bytes=5-", Some(("If-Range", held))).await;
            assert_eq!(part.status, status, "{what}");
        }

        // All of an empty file is within any range.
        tmp.write("empty", "");
        let empty = ask(&addr, "GET", "/empty", &[("Range", "bytes=0-9")]).await;
        assert_eq!(empty.status, 200);
    });
}

#[test]
fn a_copy_that_still_holds_is_not_sent_again() {
    giong::block_on(async {
        let tmp = Scratch::new("cache");
        tmp.write("a.txt", "one");
        tmp.date("a.txt", DATE);
        let site = tmp.dir("").cache_control("public, max-age=60");
        let addr = serve(Router::new().get("/{*path}", site.route()));
        let first = get(&addr, "/a.txt").await;
        let etag = first.get("etag").to_string();
        let weak = format!("\"x\" , W/{etag}");
        let (before, at, after) = (
            "Sun, 06 Nov 1994 08:49:36 GMT",
            "Sun, 06 Nov 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 08:49:38 GMT",
        );
        let none = "\"x\"";
        let cases: &[(&[(&str, &str)], u16)] = &[
            (&[("If-None-Match", &etag)], 304),
            (&[("If-None-Match", &weak)], 304),
            (&[("If-None-Match", "*")], 304),
            (&[("If-None-Match", none)], 200),
            (&[("If-None-Match", none), ("If-None-Match", &etag)], 304),
            (&[("If-Modified-Since", at)], 304),
            (&[("If-Modified-Since", after)], 304),
            (&[("If-Modified-Since", before)], 200),
            (&[("If-Modified-Since", "yesterday")], 200),
            // The tag counts, and not the date beside it.
            (&[("If-None-Match", none), ("If-Modified-Since", at)], 200),
            (&[("If-Match", &etag)], 200),
            (&[("If-Match", "*")], 200),
            (&[("If-Match", none)], 412),
            (&[("If-Match", &weak)], 412),
            (&[("If-Unmodified-Since", at)], 200),
            (&[("If-Unmodified-Since", before)], 412),
            (&[("If-Match", &etag), ("If-Unmodified-Since", before)], 200),
            // The conditions come before the range.
            (&[("If-None-Match", &etag), ("Range", "bytes=9-")], 304),
        ];
        for (headers, status) in cases {
            for method in ["GET", "HEAD"] {
                let answer = ask(&addr, method, "/a.txt", headers).await;
                assert_eq!(answer.status, *status, "{method} {headers:?}");
                if answer.status == 304 {
                    assert!(answer.body.is_empty());
                    assert_eq!(answer.get("etag"), etag);
                    assert_eq!(answer.get("cache-control"), "public, max-age=60");
                }
            }
        }

        // Another version, of the same length and in the same second.
        tmp.write("a.txt", "two");
        fs::File::options()
            .write(true)
            .open(tmp.0.join("a.txt"))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::new(DATE, 5_000_000))
            .unwrap();
        let changed = ask(&addr, "GET", "/a.txt", &[("If-None-Match", &etag)]).await;
        assert_eq!((changed.status, changed.text()), (200, "two"));

        // A date that is none makes no version.
        tmp.date("a.txt", 315_532_800); // 1980-01-01
        let undated = ask(&addr, "GET", "/a.txt", &[("If-Modified-Since", at)]).await;
        assert_eq!((undated.status, undated.get("etag")), (200, ""));
        assert_eq!(undated.get("last-modified"), "");
    });
}

#[test]
fn a_single_page_application() {
    giong::block_on(async {
        let tmp = Scratch::new("spa");
        tmp.write("index.html", "<div id=app>");
        tmp.write("app.js", "run()");
        let site = tmp.dir("").fallback("index.html").route();
        let api = |_req: Req| async { Ok(Response::text("users")) };
        let addr = serve(
            Router::new()
                .get("/api/users", api)
                .get("/", site.clone())
                .get("/{*path}", site),
        );
        let page = [("Accept", "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8")];
        for path in ["/", "/orders/7", "/orders/"] {
            let answer = ask(&addr, "GET", path, &page).await;
            assert_eq!(
                (answer.status, answer.text()),
                (200, "<div id=app>"),
                "{path}"
            );
            assert_eq!(answer.get("content-type"), "text/html; charset=utf-8");
            let varies = if path == "/" { "" } else { "Accept" };
            assert_eq!(answer.get("vary"), varies, "{path}");
        }
        assert_eq!(get(&addr, "/app.js").await.text(), "run()");
        assert_eq!(get(&addr, "/api/users").await.text(), "users");
        // A script that is missing is missing.
        let script = ask(&addr, "GET", "/old.js", &[("Accept", "*/*")]).await;
        assert_eq!(script.status, 404);
    });
}

#[test]
fn one_file_from_a_handler() {
    giong::block_on(async {
        let tmp = Scratch::new("one");
        tmp.write("7.pdf", "%PDF");
        let base = tmp.0.clone();
        let invoice = move |req: Req| {
            let base = base.clone();
            async move {
                let id: u64 = req.param("id")?;
                let name = if id == 0 {
                    String::new()
                } else {
                    format!("{id}.pdf")
                };
                let resp = files::send(&req, base.join(name)).await?;
                Ok::<_, Error>(resp.header("Content-Disposition", "attachment"))
            }
        };
        let addr = serve(Router::new().get("/invoices/{id}", invoice));
        let pdf = get(&addr, "/invoices/7").await;
        assert_eq!((pdf.status, pdf.text()), (200, "%PDF"));
        assert_eq!(pdf.get("content-type"), "application/pdf");
        assert_eq!(pdf.get("content-disposition"), "attachment");
        assert_eq!(get(&addr, "/invoices/8").await.status, 404);
        // A directory.
        assert_eq!(get(&addr, "/invoices/0").await.status, 404);
    });
}

#[test]
fn text_is_compressed_and_its_tag_still_holds() {
    giong::block_on(async {
        let tmp = Scratch::new("gzip");
        let js = "let a = 1;\n".repeat(30_000);
        tmp.write("a.js", &js);
        tmp.write("large.js", js.repeat(4));
        tmp.write("a.png", &js);
        let addr = serve(
            Router::new()
                .get("/{*path}", tmp.dir("").route())
                .layer(Compression::new()),
        );
        let gzip = ("Accept-Encoding", "gzip");
        let first = ask(&addr, "GET", "/a.js", &[gzip]).await;
        assert_eq!(first.get("content-encoding"), "gzip");
        assert!(first.body.len() < 10_000);
        let head = ask(&addr, "HEAD", "/a.js", &[gzip]).await;
        assert_eq!(head.get("content-length"), first.get("content-length"));
        assert_eq!(get(&addr, "/a.js").await.text(), js);
        // More than is read, no text, or a part.
        let part = [gzip, ("Range", "bytes=0-299999")];
        for (path, headers, len) in [
            ("/large.js", &part[..1], 4 * js.len()),
            ("/a.png", &part[..1], js.len()),
            ("/a.js", &part[..], 300_000),
        ] {
            let plain = ask(&addr, "GET", path, headers).await;
            assert_eq!(plain.get("content-encoding"), "", "{path}");
            assert_eq!(plain.body.len(), len, "{path}");
        }
        let etag = first.get("etag");
        assert!(etag.starts_with("W/"), "{etag}");
        let held = [gzip, ("If-None-Match", etag)];
        assert_eq!(ask(&addr, "GET", "/a.js", &held).await.status, 304);
    });
}

#[test]
fn a_directory_that_is_not_there_yet_and_one_that_is_replaced() {
    giong::block_on(async {
        let tmp = Scratch::new("replaced");
        let addr = serve(Router::new().get("/{*path}", tmp.dir("dist").route()));
        assert_eq!(get(&addr, "/a.txt").await.status, 500);
        tmp.write("dist/a.txt", "one");
        assert_eq!(get(&addr, "/a.txt").await.text(), "one");
        // On Windows an open directory stays where it is.
        if cfg!(unix) {
            tmp.write("next/a.txt", "two");
            fs::rename(tmp.0.join("dist"), tmp.0.join("old")).unwrap();
            fs::rename(tmp.0.join("next"), tmp.0.join("dist")).unwrap();
            let start = SystemTime::now();
            while get(&addr, "/a.txt").await.text() != "two" {
                assert!(start.elapsed().unwrap() < Duration::from_secs(30));
                giong::time::sleep(Duration::from_millis(50)).await;
            }
        }
    });
}

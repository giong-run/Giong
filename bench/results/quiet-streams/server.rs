//! The server measured here: `live PORT`. `GET /events` opens an event stream that says hello
//! and then waits; `GET /say` sends one event to everyone. With `TLS_CERT` and `TLS_KEY` set
//! to files it speaks TLS.
use giong::net::TcpListener;
use giong_http::{Body, BodySender, Request, Response, Server};
use std::cell::RefCell;
use std::rc::Rc;

fn main() -> std::io::Result<()> {
    let addr = format!("127.0.0.1:{}", std::env::args().nth(1).unwrap());
    giong::Builder::new().workers(1).build()?.run(move |_| {
        let addr = addr.clone();
        async move {
            let events: Rc<RefCell<Vec<BodySender>>> = Rc::default();
            let listener = TcpListener::bind(addr.as_str()).expect("bind");
            let handler = move |req: Request| {
                let events = events.clone();
                async move {
                    match req.path() {
                        "/events" => {
                            let (tx, body) = Body::channel();
                            drop(giong::spawn(async move {
                                if tx.send("data: hello\n\n").await.is_ok() {
                                    events.borrow_mut().push(tx);
                                }
                            }));
                            Response::new(200)
                                .header("Content-Type", "text/event-stream")
                                .body(body)
                        }
                        "/say" => {
                            let list = std::mem::take(&mut *events.borrow_mut());
                            for tx in &list {
                                let _ = tx.send("data: news\n\n").await;
                            }
                            *events.borrow_mut() = list;
                            Response::new(200).body("ok")
                        }
                        _ => Response::new(404),
                    }
                }
            };
            if let Some(cert) = std::env::var_os("TLS_CERT") {
                let key = std::env::var_os("TLS_KEY").expect("TLS_KEY");
                let (cert, key) = (std::fs::read(cert).unwrap(), std::fs::read(key).unwrap());
                let certs = giong_tls::Certificates::from_pem(&cert, &key).unwrap();
                let acceptor = giong_tls::TlsAcceptor::with_certificates(&certs).unwrap();
                Server::new()
                    .max_connections(50_000)
                    .serve_tls(listener, acceptor, handler)
                    .await;
                return;
            }
            Server::new()
                .max_connections(50_000)
                .serve(listener, handler)
                .await;
        }
    })?;
    Ok(())
}

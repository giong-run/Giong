//! `PORT=.. WORKERS=.. FILE=.. [CERT=.. KEY=..] request-bodies-giong`: takes
//! request bodies whole (`/whole`) and as they arrive (`/live/stream`), and
//! answers with 900,000 bytes from memory or with a file.

use giong_web::{Body, Error, Req, Response, Router, Server};

async fn whole(req: Req) -> Result<Response, Error> {
    Ok(Response::text(req.body().len().to_string()))
}

async fn stream(req: Req) -> Result<Response, Error> {
    let mut got = 0;
    if let Some(body) = req.body_stream() {
        while let Some(piece) = body.chunk().await? {
            got += piece.len();
        }
    }
    Ok(Response::text(got.to_string()))
}

async fn small(_: Req) -> Result<Response, Error> {
    Ok(Response::text("Hello, World!"))
}

async fn bytes(_: Req) -> Result<Response, Error> {
    Ok(Response::new(200).body(vec![b'x'; 900_000]))
}

async fn file(_: Req) -> Result<Response, Error> {
    let file = giong::fs::File::open(std::env::var("FILE").unwrap()).await?;
    Ok(Response::new(200).body(Body::file(file)?))
}

fn main() -> std::io::Result<()> {
    let number = |name| std::env::var(name).unwrap().parse::<usize>().unwrap();
    let addr = format!("127.0.0.1:{}", number("PORT"));
    let tls = std::env::var("CERT").ok().map(|cert| {
        let key = std::fs::read(std::env::var("KEY").unwrap()).unwrap();
        let certs = giong_tls::Certificates::from_pem(&std::fs::read(cert).unwrap(), &key);
        giong_tls::TlsAcceptor::with_certificates(&certs.unwrap()).unwrap()
    });
    let app = || {
        let streamed = Router::new().post("/stream", stream).stream_bodies(1 << 30);
        Router::new()
            .post("/whole", whole)
            .get("/small", small)
            .get("/bytes", bytes)
            .get("/file", file)
            .nest("/live", streamed)
            .build(())
    };
    let runtime = giong::Builder::new().workers(number("WORKERS")).build()?;
    runtime.run(move |_| {
        let (addr, tls) = (addr.clone(), tls.clone());
        async move {
            let listener = giong::net::TcpListener::bind(addr).unwrap();
            let server = Server::new().max_body_size(32 << 20);
            let _ = match tls {
                Some(tls) => server.serve_tls(listener, tls, app()).await,
                None => server.serve(listener, app()).await,
            };
        }
    })
}

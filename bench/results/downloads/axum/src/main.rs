use axum::{body::{Body, Bytes}, extract::Query, routing::get, Router};
use serde::Deserialize;
#[derive(Deserialize)]
struct Q { n: Option<usize>, size: Option<usize>, chunk: Option<usize> }
fn all() -> &'static [u8] {
    static B: std::sync::OnceLock<&'static [u8]> = std::sync::OnceLock::new();
    B.get_or_init(|| Vec::leak((0..16usize << 20).map(|i| b'a' + (i % 26) as u8).collect()))
}
async fn stat(Query(q): Query<Q>) -> Bytes { Bytes::from_static(&all()[..q.size.unwrap_or(65536).min(16 << 20)]) }
async fn owned(Query(q): Query<Q>) -> Vec<u8> { vec![b'x'; q.n.unwrap_or(65536).min(16 << 20)] }
async fn stream(Query(q): Query<Q>) -> Body {
    let (size, chunk) = (q.size.unwrap_or(1 << 20), q.chunk.unwrap_or(65536).max(1));
    Body::from_stream(futures_util::stream::unfold(0usize, move |sent| async move {
        if sent >= size { return None; }
        let n = chunk.min(size - sent);
        let at = if sent + n <= 16 << 20 { sent } else { 0 };
        Some((Ok::<_, std::io::Error>(Bytes::copy_from_slice(&all()[at..at + n])), sent + n))
    }))
}
#[tokio::main]
async fn main() {
    let f = std::env::var("FILE").unwrap();
    let app = Router::new().route("/static", get(stat)).route("/bytes", get(owned)).route("/stream", get(stream))
        .route_service("/file", tower_http::services::ServeFile::new(f));
    rustls::crypto::ring::default_provider().install_default().unwrap();
    let addr = std::env::var("ADDR").unwrap().parse().unwrap();
    if let Ok(cert) = std::env::var("TLS_CERT") {
        let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, std::env::var("TLS_KEY").unwrap()).await.unwrap();
        axum_server::bind_rustls(addr, tls).map(|t| t.acceptor(axum_server::accept::NoDelayAcceptor::new())).serve(app.into_make_service()).await.unwrap();
    } else {
        axum_server::bind(addr).acceptor(axum_server::accept::NoDelayAcceptor::new()).serve(app.into_make_service()).await.unwrap();
    }
}

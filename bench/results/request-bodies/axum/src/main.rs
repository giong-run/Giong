//! The server of `../giong`, on axum. `TOKIO_WORKER_THREADS` for the workers.

use axum::body::{Body, Bytes};
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use axum::Router;
use axum_server::accept::NoDelayAcceptor;
use axum_server::tls_rustls::RustlsConfig;
use futures_util::StreamExt;

async fn stream(body: Body) -> String {
    let mut pieces = body.into_data_stream();
    let mut got = 0;
    while let Some(Ok(piece)) = pieces.next().await {
        got += piece.len();
    }
    got.to_string()
}

#[tokio::main]
async fn main() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let app = Router::new()
        .route(
            "/whole",
            post(|b: Bytes| async move { b.len().to_string() }),
        )
        .route("/live/stream", post(stream))
        .route("/small", get(|| async { "Hello, World!" }))
        .route("/bytes", get(|| async { vec![b'x'; 900_000] }))
        .route_service(
            "/file",
            tower_http::services::ServeFile::new(std::env::var("FILE").unwrap()),
        )
        .layer(DefaultBodyLimit::disable())
        .into_make_service();
    let addr = format!("127.0.0.1:{}", std::env::var("PORT").unwrap());
    let server = axum_server::bind(addr.parse().unwrap()).acceptor(NoDelayAcceptor::new());
    let Ok(cert) = std::env::var("CERT") else {
        return server.serve(app).await.unwrap();
    };
    let tls = RustlsConfig::from_pem_file(cert, std::env::var("KEY").unwrap()).await;
    axum_server::bind_rustls(addr.parse().unwrap(), tls.unwrap())
        .map(|acceptor| acceptor.acceptor(NoDelayAcceptor::new()))
        .serve(app)
        .await
        .unwrap()
}

//! `static-axum ADDR DIR`: DIR on ADDR with tower-http's ServeDir, one
//! worker (its file reads go to Tokio's blocking threads).

use axum::serve::ListenerExt;
use axum::Router;
use tower_http::services::ServeDir;

fn main() {
    let mut args = std::env::args().skip(1);
    let (addr, dir) = (args.next().unwrap(), args.next().unwrap());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
        // Without it each small file waits for a delayed acknowledgement.
        let listener = listener.tap_io(|tcp| tcp.set_nodelay(true).unwrap());
        let app = Router::new().fallback_service(ServeDir::new(dir));
        axum::serve(listener, app).await.unwrap();
    });
}

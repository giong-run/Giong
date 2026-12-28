//! `static-giong ADDR DIR`: DIR on ADDR with giong-web's `files::Dir`, one
//! worker.

use giong::net::TcpListener;
use giong_web::files::Dir;
use giong_web::{Router, Server};

fn main() {
    let mut args = std::env::args().skip(1);
    let (addr, dir) = (args.next().unwrap(), args.next().unwrap());
    giong::block_on(async {
        let app = Router::new()
            .get("/{*path}", Dir::new(dir).route())
            .build(());
        Server::new()
            .serve(TcpListener::bind(addr).unwrap(), app)
            .await;
    });
}

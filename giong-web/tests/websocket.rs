//! A WebSocket route behind the router and the usual middleware: the
//! `101` passes through them, and the connection works after it.

use std::time::Duration;

use giong::net::TcpListener;
use giong_http::client::Client;
use giong_web::middleware::{Compression, Cors, Logger, RequestId, Timeout};
use giong_web::websocket::{self, Config, Message};
use giong_web::{Error, Req, Response, Router, Server, Sink};

async fn live(req: Req<&'static str>) -> Result<Response, Error> {
    let room: String = req.param("room")?;
    let greeting = *req.state();
    Ok(websocket::upgrade(
        req.http(),
        &Config::new(),
        move |ws| async move {
            let _ = ws.send(format!("{greeting} {room}")).await;
            while let Ok(Some(msg)) = ws.recv().await {
                if ws.send(msg).await.is_err() {
                    break;
                }
            }
        },
    ))
}

#[test]
fn a_websocket_route_behind_middleware() {
    giong::block_on(async {
        let app = Router::new()
            .get("/live/{room}", live)
            .get("/plain", |_req: Req<&'static str>| async {
                Ok(Response::text("plain"))
            })
            .layer(RequestId::new())
            .layer(Logger::new(Sink::Custom(std::rc::Rc::new(|_: &str| {}))))
            .layer(Cors::new().allow_any_origin())
            .layer(Compression::new())
            .layer(Timeout::new(Duration::from_millis(200)))
            .build("welcome to");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        giong::spawn(async move { Server::new().serve(listener, app).await });

        let ws = Client::new()
            .websocket(&format!("ws://127.0.0.1:{port}/live/lobby"))
            .connect()
            .await
            .unwrap();
        assert_eq!(
            ws.recv().await.unwrap(),
            Some(Message::Text("welcome to lobby".into()))
        );
        // Longer than the Timeout middleware's limit: the connection is not
        // the handler's request, and goes on.
        giong::time::sleep(Duration::from_millis(300)).await;
        let body = "x".repeat(10_000);
        ws.send(body.as_str()).await.unwrap();
        assert_eq!(ws.recv().await.unwrap(), Some(Message::Text(body)));
        ws.close(websocket::CloseCode::NORMAL, "").await.unwrap();
        assert_eq!(ws.recv().await.unwrap(), None);

        let plain = Client::new()
            .get(&format!("http://127.0.0.1:{port}/plain"))
            .send()
            .await
            .unwrap();
        assert_eq!(plain.text().unwrap(), "plain");
    });
}

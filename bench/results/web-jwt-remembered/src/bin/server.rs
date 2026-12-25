//! The server: `GET /me` behind `middleware::Jwt` with the key of `$ALG`, on
//! one worker.
use giong::net::TcpListener;
use giong_web::jwt::{Hmac, JwtKeys};
use giong_web::middleware::Jwt;
use giong_web::{Error, Req, Response, Router, Server};

#[derive(serde::Deserialize)]
struct Claims {
    role: String,
}
async fn me(req: Req) -> Result<Response, Error> {
    let claims: Claims = req.claims()?;
    Ok(Response::text(format!(
        "{} {}",
        req.subject().unwrap_or(""),
        claims.role
    )))
}
fn keys() -> JwtKeys {
    let dir = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../giong-web/tests/jwt-keys/"
    );
    let f = |n: &str| std::fs::read_to_string(format!("{dir}{n}")).unwrap();
    let k = JwtKeys::new();
    match std::env::var("ALG").unwrap().as_str() {
        "EdDSA" => k.ed25519_pem(None, &f("ed25519.pub.pem")).unwrap(),
        "ES256" => k.ec_pem(None, &f("p256.pub.pem")).unwrap(),
        "RS256" => k.rsa_pem(None, &f("rsa2048.pub.pem")).unwrap(),
        "HS256" => k.hmac(
            None,
            Hmac::Hs256,
            b"a shared secret of more than thirty-two bytes",
        ),
        a => panic!("{a}"),
    }
}
fn main() -> std::io::Result<()> {
    giong::Builder::new().workers(1).build()?.run(|_| async {
        let app = Router::new()
            .get("/me", me)
            .layer(Jwt::new(keys()))
            .build(());
        let l = TcpListener::bind("127.0.0.1:3055").unwrap();
        Server::new().serve(l, app).await;
    })
}

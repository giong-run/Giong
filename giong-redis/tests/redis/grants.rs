//! The password as a capability grant's secret (`unstable-grants`): revealed
//! only to the server it is bound to.

use std::io;

use giong::grant::{self, Grant, Secret};
use giong::task::Scope;
use giong_redis::{Client, Config, ErrorKind};

use crate::run;
use crate::server::APP;

#[test]
fn a_password_secret_goes_only_to_its_server() {
    run(|s| async move {
        let port = s.port;
        let password = Secret::new("REDIS", APP.1.as_bytes().to_vec());
        let g = Grant::builder("redis")
            .connect(&format!("localhost:{port}"))
            .connect_net("127.0.0.1", Some(port))
            .secret(&password, &format!("localhost:{port}"))
            .build()
            .unwrap();
        Scope::new()
            .grant(g)
            .run(async {
                let secret = grant::secret("REDIS")?;
                let config = |host: &str| {
                    Config::new()
                        .host(host)
                        .port(port)
                        .user(APP.0)
                        .password_secret(secret.clone())
                };
                let client = Client::connect(&config("localhost")).await.unwrap();
                drop(client);
                // By address: where the connection goes is not known, so the
                // password is not sent.
                let e = Client::connect(&config("127.0.0.1")).await.err().unwrap();
                assert_eq!(e.kind(), ErrorKind::Auth, "{e}");
                assert!(e.to_string().contains("GIONG-E0054"), "{e}");
                Ok::<_, io::Error>(())
            })
            .await
            .unwrap();
    });
}

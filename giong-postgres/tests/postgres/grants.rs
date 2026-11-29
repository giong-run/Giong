//! The password as a capability grant's secret (`unstable-grants`): revealed
//! only to the server it is bound to.

use std::io;

use giong::grant::{self, Grant, Secret};
use giong::task::Scope;
use giong_postgres::{Client, Config, ErrorKind};

use crate::run;
use crate::server::SCRAM_USER;

#[test]
fn a_password_secret_goes_only_to_its_server() {
    run(|s| async move {
        let port = s.port;
        let password = Secret::new("PG", SCRAM_USER.1.as_bytes().to_vec());
        let g = Grant::builder("postgres")
            .connect(&format!("localhost:{port}"))
            .connect_net("127.0.0.1", Some(port))
            .secret(&password, &format!("localhost:{port}"))
            .build()
            .unwrap();
        Scope::new()
            .grant(g)
            .run(async {
                let secret = grant::secret("PG")?;
                let config = |host: &str| {
                    Config::new()
                        .host(host)
                        .port(port)
                        .user(SCRAM_USER.0)
                        .database("postgres")
                        .password_secret(secret.clone())
                };
                let client = Client::connect(&config("localhost")).await.unwrap();
                let row = client.query_one("SELECT 1", &[]).await.unwrap();
                assert_eq!(row.get::<i32>(0).unwrap(), 1);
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

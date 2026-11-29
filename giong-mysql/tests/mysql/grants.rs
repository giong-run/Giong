//! The password as a capability grant's secret (`unstable-grants`): revealed
//! only to the server it is bound to.

use std::io;

use giong::grant::{self, Grant, Secret};
use giong::task::Scope;
use giong_mysql::{Client, Config, ErrorKind};

use crate::run;
use crate::server::{DATABASE, NATIVE_USER};

#[test]
fn a_password_secret_goes_only_to_its_server() {
    run(|s| async move {
        // mysql_native_password: one round trip, with no TLS or RSA key to
        // set up for the password.
        if !s.has_native {
            eprintln!("skipping: the server has no mysql_native_password");
            return;
        }
        let port = s.port;
        let password = Secret::new("MYSQL", NATIVE_USER.1.as_bytes().to_vec());
        let g = Grant::builder("mysql")
            .connect(&format!("localhost:{port}"))
            .connect_net("127.0.0.1", Some(port))
            .secret(&password, &format!("localhost:{port}"))
            .build()
            .unwrap();
        Scope::new()
            .grant(g)
            .run(async {
                let secret = grant::secret("MYSQL")?;
                let config = |host: &str| {
                    Config::new()
                        .host(host)
                        .port(port)
                        .user(NATIVE_USER.0)
                        .database(DATABASE)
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

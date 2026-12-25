//! `giong_http::acme` against Pebble, the test authority of Let's Encrypt,
//! which verifies every signature, reads the certificate request and
//! checks the names. Run by scripts/acme-pebble.sh, which starts Pebble;
//! without it the test passes at once.

use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use giong::net::TcpListener;
use giong_http::acme::{Acme, Renewer};
use giong_http::client::Client;
use giong_http::{Request, Response, Server};
use giong_json::json;
use giong_tls::{TlsAcceptor, TlsConnector};

const NAMES: &[&str] = &["one.example.com", "two.example.com"];
/// Where Pebble expects the names, for want of port 443.
const PORT: u16 = 5001;

fn client(trust: &[u8]) -> Client {
    let tls = TlsConnector::with_root_pem(trust).unwrap();
    Client::builder().tls(tls).build()
}

/// Runs a server on port 5001 with `acme`'s certificates while `then` runs.
fn serve<F: Future>(acme: Acme, then: impl FnOnce(Renewer) -> F) -> F::Output {
    let runtime = giong::Builder::new().workers(1).build().unwrap();
    let renewer = acme.start(&runtime.handle()).unwrap();
    let handle = runtime.handle();
    let acceptor = TlsAcceptor::with_certificates(renewer.certificates()).unwrap();
    let server = std::thread::spawn(move || {
        runtime
            .run(move |_| {
                let acceptor = acceptor.clone();
                async move {
                    let listener = TcpListener::bind(("0.0.0.0", PORT)).unwrap();
                    let hello = |_: Request| async { Response::text("hello") };
                    Server::new().serve_tls(listener, acceptor, hello).await;
                }
            })
            .unwrap();
    });
    let result = giong::block_on(async {
        let ready = giong::time::timeout(Duration::from_secs(60), renewer.ready()).await;
        assert!(ready.is_ok(), "{:?}", renewer.status());
        then(renewer.clone()).await
    });
    handle.shutdown();
    server.join().unwrap();
    result
}

/// A client that trusts Pebble's root takes the certificate for each name.
async fn both_names_are_served(root: &[u8]) {
    let connector = TlsConnector::with_root_pem(root).unwrap();
    for name in NAMES {
        let tcp = giong::net::TcpStream::connect(("127.0.0.1", PORT)).await;
        connector.connect(name, tcp.unwrap()).await.unwrap();
    }
}

#[test]
fn certificates_from_pebble() {
    let var = std::env::var_os;
    let Some(trust) = var("GIONG_TEST_PEBBLE_TRUST") else {
        eprintln!("skipped: started by scripts/acme-pebble.sh only");
        return;
    };
    let trust = std::fs::read(trust).unwrap();
    let state = PathBuf::from(var("GIONG_TEST_PEBBLE_STATE").unwrap());
    let acme = || {
        let acme = Acme::new("https://localhost:14000/dir", &state)
            .certificate(NAMES)
            .agree_to_terms()
            .contact("admin@example.com")
            .tls(TlsConnector::with_root_pem(&trust).unwrap());
        match std::env::var("GIONG_TEST_PEBBLE_ACCOUNT") {
            Ok(account) => {
                let (id, key) = account.split_once(':').unwrap();
                acme.external_account(id, key)
            }
            Err(_) => acme.profile("shortlived"),
        }
    };
    let root = giong::block_on(async {
        let url = "https://localhost:15000/roots/0";
        client(&trust).get(url).send().await.unwrap().into_body()
    });
    let saved = |extension: &str| {
        let files = std::fs::read_dir(&state)
            .unwrap()
            .map(|e| e.unwrap().path());
        let mut files = files.filter(|p| {
            p.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("cert-")
                && p.extension().unwrap() == extension
        });
        files.next().unwrap()
    };

    let served = &root;
    let first = serve(acme(), |renewer| async move {
        both_names_are_served(served).await;
        renewer.status()[0].expires.unwrap()
    });
    let certificate = std::fs::read_to_string(saved("pem")).unwrap();
    let begin = certificate.find("-----BEGIN CERTIFICATE").unwrap();

    // The authority wants it replaced at once. The advice is asked for
    // again when the file that says when is gone.
    let advice = json!({"suggestedWindow": {
        "start": "2026-01-01T00:00:00Z",
        "end": "2026-01-02T00:00:00Z",
    }});
    let request = json!({
        "Certificate": certificate[begin..],
        "ARIResponse": advice.to_string(),
    });
    giong::block_on(async {
        let url = "https://localhost:15000/set-renewal-info/";
        let set = client(&trust).post(url).json(request.to_string());
        set.send().await.unwrap().error_for_status().unwrap();
    });
    std::fs::remove_file(saved("json")).unwrap();
    serve(acme(), |renewer| async move {
        let started = std::time::Instant::now();
        while renewer.status()[0].expires.unwrap() <= first {
            assert!(started.elapsed() < Duration::from_secs(60), "{renewer:?}");
            assert_eq!(renewer.status()[0].last_error, None);
            giong::time::sleep(Duration::from_millis(50)).await;
        }
        both_names_are_served(&root).await;
    });
}

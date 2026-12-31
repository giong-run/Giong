//! A call under a capability grant (giong's `unstable-grants`; this crate has
//! no feature for it).

mod common;

use std::io;

use common::*;
use giong::error::Code as ErrorCode;
use giong::grant::{is_refusal, Grant};
use giong_grpc::{CallOptions, Channel, Code};

/// A refusal is no trouble of the server's: it is not `UNAVAILABLE`, which
/// asks for another try, and it is known as what it is, also in a clone and as
/// an [`io::Error`].
#[test]
fn a_call_needs_the_grant_of_whoever_makes_it() {
    giong::block_on(async {
        let base = serve(test_server());
        let call = async || {
            let client = TestServiceClient::new(Channel::new(&base).unwrap());
            let empty = Empty::default();
            let answer = client.empty_call(&empty, CallOptions::new()).await;
            answer.map(drop)
        };
        let nothing = Grant::builder("nothing").build().unwrap();
        let status = nothing.scope(call).await.unwrap_err();
        assert_eq!(status.code(), Code::Internal, "{status}");
        assert_eq!(status.error_code(), Some(ErrorCode::GrantDenied));
        assert!(status.message().contains("grant \"nothing\""), "{status}");
        assert!(is_refusal(&status), "{status}");
        let kept = status.clone();
        assert_eq!(kept, status);
        assert!(is_refusal(&io::Error::from(kept)));

        let server = base.strip_prefix("http://").unwrap();
        let server = Grant::builder("one server").connect(server).build();
        server.unwrap().scope(call).await.unwrap();
    });
}

//! The generated code checked into this crate is what giong-grpc-build
//! generates today from `proto/`. Run with `GIONG_GRPC_REGENERATE=1` to
//! rewrite it after a change to the generator or to a `.proto`.

use std::fs;
use std::path::Path;

#[test]
fn the_external_processing_messages_are_current() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let include = root.join("proto");
    let file = include.join("envoy/service/ext_proc/v3/external_processor.proto");
    let fresh = std::env::temp_dir().join(format!("giong-gateway-{}-ext-proc", std::process::id()));
    giong_grpc_build::Config::new()
        .compile_to(&[file], &[&include], &fresh)
        .unwrap();
    let generated = fs::read_to_string(&fresh).unwrap();
    let _ = fs::remove_file(&fresh);
    let path = root.join("src/epp/generated.rs");
    if std::env::var_os("GIONG_GRPC_REGENERATE").is_some() {
        fs::write(&path, &generated).unwrap();
        return;
    }
    let current = fs::read_to_string(&path).unwrap_or_default();
    assert!(
        current == generated,
        "src/epp/generated.rs is out of date: run `GIONG_GRPC_REGENERATE=1 cargo test -p \
         giong-gateway --test generated` and commit the result"
    );
}

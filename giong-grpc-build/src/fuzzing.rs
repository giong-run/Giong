//! Entry points for the fuzz targets in `giong-grpc-build/fuzz`.

/// Up to three `.proto` files (`a.proto`, `b.proto`, `c.proto`, split at
/// NUL bytes, free to import each other and the built-in files) compiled,
/// and the code generated for them: never panics, never hangs.
pub fn proto_files(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let names = ["a.proto", "b.proto", "c.proto"];
    let sources: Vec<(&str, &str)> = names.iter().copied().zip(text.split('\0')).collect();
    if let Ok(fds) = crate::compiler::compile_sources(&sources) {
        let _ = crate::Config::new().generate(&fds);
    }
}

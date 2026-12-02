//! The compiler against protox, the referee: the same files must give the
//! same descriptors (comments and positions aside), so the same code.

use std::path::{Path, PathBuf};

use prost_types::FileDescriptorSet;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// Compiles with both and compares.
fn same(files: &[PathBuf], includes: &[PathBuf]) {
    let mut want = protox::compile(files, includes).expect("protox compiles it");
    for f in &mut want.file {
        f.source_code_info = None;
    }
    let got = super::compile(files, includes).unwrap_or_else(|e| panic!("{e}"));
    assert_same(&got, &want);
    let config = crate::Config::new();
    assert_eq!(config.generate(&got), config.generate(&want));
}

fn assert_same(got: &FileDescriptorSet, want: &FileDescriptorSet) {
    let names = |s: &FileDescriptorSet| {
        s.file
            .iter()
            .map(|f| f.name().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(got), names(want), "files and their order");
    for (g, w) in got.file.iter().zip(&want.file) {
        if g != w {
            let g = format!("{g:#?}");
            let w = format!("{w:#?}");
            let (gl, wl): (Vec<_>, Vec<_>) = (g.lines().collect(), w.lines().collect());
            let at = gl
                .iter()
                .zip(&wl)
                .position(|(a, b)| a != b)
                .unwrap_or(gl.len().min(wl.len()));
            let from = at.saturating_sub(12);
            panic!(
                "{} differs at line {at}\n--- ours\n{}\n--- protox\n{}",
                w.lines().nth(1).unwrap_or_default(),
                gl[from..(at + 6).min(gl.len())].join("\n"),
                wl[from..(at + 6).min(wl.len())].join("\n"),
            );
        }
    }
}

#[test]
fn the_repository_protos_compile_as_protox_compiles_them() {
    let r = root();
    if !r.join("giong-grpc/proto").exists() {
        return; // run without the source tree (scripts/kernels.sh copies only the binaries)
    }
    let cases: &[(&str, &str)] = &[
        ("examples/grpc-hello/proto", "greeter.proto"),
        ("examples/proto-hello/proto", "shop.proto"),
        ("bench/grpc-giong/proto", "bench.proto"),
        ("bench/proto/proto", "bench.proto"),
        ("giong-grpc/proto", "grpc/health/v1/health.proto"),
        ("giong-grpc/proto", "grpc/reflection/v1/reflection.proto"),
        (
            "giong-grpc/proto",
            "grpc/reflection/v1alpha/reflection.proto",
        ),
        ("giong-grpc/proto", "grpc/testing/test.proto"),
        ("giong-proto/conformance/proto", "conformance.proto"),
        (
            "giong-proto/conformance/proto",
            "test_messages_proto2.proto",
        ),
        (
            "giong-proto/conformance/proto",
            "test_messages_proto3.proto",
        ),
    ];
    for (inc, file) in cases {
        let inc = r.join(inc);
        same(&[inc.join(file)], &[inc]);
    }
}

#[test]
fn the_builtin_files_compile_as_protox_compiles_them() {
    let inc = Path::new(env!("CARGO_MANIFEST_DIR")).join("proto");
    for (name, _) in super::BUILTIN {
        same(&[inc.join(name)], std::slice::from_ref(&inc));
    }
}

fn testdata() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/compiler/testdata")
}

#[test]
fn options_extensions_groups_and_defaults_compile_as_protox_compiles_them() {
    let inc = testdata();
    if !inc.exists() {
        return; // run without the source tree (scripts/kernels.sh copies only the binaries)
    }
    same(
        &[inc.join("options.proto"), inc.join("proto3.proto")],
        std::slice::from_ref(&inc),
    );
}

/// Writes `files` to a fresh directory and compiles the first with both.
fn both(
    case: &str,
    files: &[(&str, &str)],
) -> (Result<FileDescriptorSet, String>, Result<(), String>) {
    let dir = std::env::temp_dir().join(format!("giong-grpc-build-{}-{case}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (name, src) in files {
        std::fs::write(dir.join(name), src).unwrap();
    }
    let main = [dir.join(files[0].0)];
    let includes = [dir.clone()];
    let ours = super::compile(&main, &includes).map_err(|e| e.to_string());
    let theirs = protox::compile(&main, &includes)
        .map(drop)
        .map_err(|e| e.to_string());
    let _ = std::fs::remove_dir_all(&dir);
    (ours, theirs)
}

#[test]
fn what_protox_refuses_is_refused() {
    const P2: &str = "syntax = \"proto2\";\n";
    const P3: &str = "syntax = \"proto3\";\n";
    let opts = "import \"google/protobuf/descriptor.proto\";\n";
    let cases: Vec<(&str, Vec<(&str, String)>)> = vec![
        ("other-package", vec![
            ("a.proto", format!("{P2}package x;\nimport \"b.proto\";\nmessage M {{ optional W w = 1; }}")),
            ("b.proto", format!("{P2}package y;\nmessage W {{}}")),
        ]),
        ("not-imported", vec![
            ("a.proto", format!("{P2}import \"b.proto\";\nmessage M {{ optional C c = 1; }}")),
            ("b.proto", format!("{P2}import \"c.proto\";\nmessage W {{}}")),
            ("c.proto", format!("{P2}message C {{}}")),
        ]),
        ("unknown-option", vec![("a.proto", format!("{P2}message M {{ option nope = true; }}"))]),
        ("option-wrong-target", vec![("a.proto", format!(
            "{P2}{opts}extend google.protobuf.FieldOptions {{ optional int32 w = 5000; }}\n\
             message M {{ option (w) = 1; }}"))]),
        ("text-wrong-extension", vec![("a.proto", format!(
            "{P2}{opts}message R {{ optional int32 a = 1; extensions 10 to 20; }}\n\
             message S {{ extensions 10 to 20; }}\n\
             extend S {{ optional int32 e = 10; }}\n\
             extend google.protobuf.MessageOptions {{ optional R r = 5000; }}\n\
             message M {{ option (r) = {{ a: 1 [e]: 2 }}; }}"))]),
        ("text-unknown-field", vec![("a.proto", format!(
            "{P2}{opts}message R {{ optional int32 a = 1; }}\n\
             extend google.protobuf.MessageOptions {{ optional R r = 5000; }}\n\
             message M {{ option (r) = {{ b: 1 }}; }}"))]),
        ("text-twice", vec![("a.proto", format!(
            "{P2}{opts}message R {{ optional int32 a = 1; }}\n\
             extend google.protobuf.MessageOptions {{ optional R r = 5000; }}\n\
             message M {{ option (r) = {{ a: 1 a: 2 }}; }}"))]),
        ("option-twice", vec![("a.proto", format!("{P2}message M {{ option deprecated = true; option deprecated = false; }}"))]),
        ("option-type", vec![("a.proto", format!("{P2}option java_package = 5;"))]),
        ("option-enum", vec![("a.proto", format!("{P2}option optimize_for = FAST;"))]),
        ("option-range", vec![("a.proto", format!(
            "{P2}{opts}extend google.protobuf.FileOptions {{ optional int32 w = 5000; }}\noption (w) = 3000000000;"))]),
        ("map-entry", vec![("a.proto", format!("{P2}message M {{ option map_entry = true; }}"))]),
        ("number-twice", vec![("a.proto", format!("{P2}message M {{ optional int32 a = 1; optional int32 b = 1; }}"))]),
        ("number-reserved", vec![("a.proto", format!("{P2}message M {{ reserved 1 to 3; optional int32 a = 2; }}"))]),
        ("name-reserved", vec![("a.proto", format!("{P2}message M {{ reserved \"a\"; optional int32 a = 2; }}"))]),
        ("number-impl", vec![("a.proto", format!("{P2}message M {{ optional int32 a = 19500; }}"))]),
        ("number-in-extensions", vec![("a.proto", format!("{P2}message M {{ extensions 5 to 9; optional int32 a = 6; }}"))]),
        ("ranges-overlap", vec![("a.proto", format!("{P2}message M {{ extensions 5 to 9; reserved 9 to 12; }}"))]),
        ("alias", vec![("a.proto", format!("{P2}enum E {{ A = 1; B = 1; }}"))]),
        ("alias-unused", vec![("a.proto", format!("{P2}enum E {{ option allow_alias = true; A = 1; B = 2; }}"))]),
        ("enum-reserved", vec![("a.proto", format!("{P2}enum E {{ reserved 2; A = 1; B = 2; }}"))]),
        ("proto3-enum-zero", vec![("a.proto", format!("{P3}enum E {{ A = 1; }}"))]),
        ("proto3-closed-enum", vec![
            ("a.proto", format!("{P3}import \"b.proto\";\nmessage M {{ E e = 1; }}")),
            ("b.proto", format!("{P2}enum E {{ A = 0; }}")),
        ]),
        ("proto3-json", vec![("a.proto", format!("{P3}message M {{ int32 a_b = 1; int32 aB = 2; }}"))]),
        ("proto3-extension", vec![
            ("a.proto", format!("{P3}import \"b.proto\";\nextend M {{ int32 x = 10; }}")),
            ("b.proto", format!("{P2}message M {{ extensions 10 to 20; }}")),
        ]),
        ("ext-range", vec![("a.proto", format!("{P2}message M {{ extensions 10 to 20; }}\nextend M {{ optional int32 x = 30; }}"))]),
        ("ext-twice", vec![("a.proto", format!(
            "{P2}message M {{ extensions 10 to 20; }}\nextend M {{ optional int32 x = 10; optional int32 y = 10; }}"))]),
        ("defined-twice", vec![("a.proto", format!("{P2}message M {{}}\nenum M {{ A = 0; }}"))]),
        ("enum-scope", vec![("a.proto", format!("{P2}enum E {{ A = 0; }}\nenum F {{ A = 1; }}"))]),
        ("default-enum", vec![("a.proto", format!("{P2}enum E {{ A = 0; }}\nmessage M {{ optional E e = 1 [default = B]; }}"))]),
        ("default-message", vec![("a.proto", format!("{P2}message M {{ optional M m = 1 [default = 1]; }}"))]),
        ("packed-string", vec![("a.proto", format!("{P2}message M {{ repeated string s = 1 [packed = true]; }}"))]),
        ("not-a-type", vec![("a.proto", format!("{P2}message M {{ optional int32 a = 1; optional a b = 2; }}"))]),
        ("method-enum", vec![("a.proto", format!("{P2}enum E {{ A = 0; }}\nmessage M {{}}\nservice S {{ rpc X (E) returns (M); }}"))]),
        ("missing-import", vec![("a.proto", format!("{P2}import \"nope.proto\";"))]),
        ("import-cycle", vec![
            ("a.proto", format!("{P2}import \"b.proto\";")),
            ("b.proto", format!("{P2}import \"a.proto\";")),
        ]),
        ("import-twice", vec![
            ("a.proto", format!("{P2}import \"b.proto\";\nimport \"b.proto\";")),
            ("b.proto", P2.to_owned()),
        ]),
        ("syntax", vec![("a.proto", format!("{P2}message M {{ optional int32 a = 1 }}"))]),
        ("package-clash", vec![
            ("a.proto", format!("{P2}package b.M;\nimport \"b.proto\";")),
            ("b.proto", format!("{P2}package b;\nmessage M {{}}")),
        ]),
    ];
    // protoc refuses these; protox lets them through.
    let stricter = [
        "map-entry",
        "name-reserved",
        "ranges-overlap",
        "alias-unused",
        "proto3-closed-enum",
        "proto3-extension",
        "ext-twice",
        "packed-string",
    ];
    let mut wrong = Vec::new();
    for (case, files) in &cases {
        let files: Vec<(&str, &str)> = files.iter().map(|(n, s)| (*n, s.as_str())).collect();
        let (ours, theirs) = both(case, &files);
        if theirs.is_ok() != stricter.contains(case) {
            wrong.push(format!("{case}: protox says {theirs:?}"));
        }
        if std::env::var_os("SHOW").is_some() {
            eprintln!(
                "{case}: {}",
                ours.as_ref().err().map_or("ok", String::as_str)
            );
        }
        if ours.is_ok() {
            wrong.push(format!("{case}: accepted, but protox says {theirs:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Every `.proto` file under each directory in `GIONG_PROTO_CORPUS`
/// (separated by `:`; each directory is also the include directory),
/// compiled on its own by both:
///
/// ```text
/// GIONG_PROTO_CORPUS=/src/googleapis:/src/protobuf/src \
///     cargo test -p giong-grpc-build --lib corpus -- --ignored
/// ```
#[test]
#[ignore = "needs GIONG_PROTO_CORPUS"]
fn corpus_compiles_as_protox_compiles_it() {
    let dirs = std::env::var("GIONG_PROTO_CORPUS").expect("GIONG_PROTO_CORPUS is set");
    let mut wrong = Vec::new();
    let (mut same_count, mut refused) = (0, 0);
    let (mut t_ours, mut t_theirs) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
    for dir in dirs.split(':').map(PathBuf::from) {
        let mut files = Vec::new();
        let mut todo = vec![dir.clone()];
        while let Some(d) = todo.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    todo.push(p);
                } else if p.extension().is_some_and(|x| x == "proto") {
                    files.push(p);
                }
            }
        }
        files.sort();
        for f in files {
            let includes = [dir.clone()];
            let t = std::time::Instant::now();
            let theirs = protox::compile([&f], &includes);
            t_theirs += t.elapsed();
            let t = std::time::Instant::now();
            let ours = super::compile(&[&f], &includes);
            t_ours += t.elapsed();
            match (ours, theirs) {
                (Ok(g), Ok(mut w)) => {
                    for x in &mut w.file {
                        x.source_code_info = None;
                    }
                    match std::panic::catch_unwind(|| assert_same(&g, &w)) {
                        Ok(()) => same_count += 1,
                        Err(e) => wrong.push(format!(
                            "{}: {}",
                            f.display(),
                            e.downcast_ref::<String>().cloned().unwrap_or_default()
                        )),
                    }
                }
                (Err(_), Err(_)) => refused += 1,
                // protoc accepts proto2 fields whose default JSON names
                // clash (protobuf's own test data has them); protox does
                // not.
                (Ok(_), Err(e)) if e.to_string().contains("JSON name") => same_count += 1,
                (Ok(_), Err(e)) => {
                    wrong.push(format!("{}: accepted, protox says {e}", f.display()))
                }
                (Err(e), Ok(_)) => {
                    wrong.push(format!("{}: refused ({e}), protox accepts it", f.display()))
                }
            }
        }
    }
    eprintln!(
        "{same_count} the same, {refused} refused by both, {} differ",
        wrong.len()
    );
    eprintln!("time: ours {t_ours:?}, protox {t_theirs:?}");
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

#[test]
fn files_given_as_text_import_each_other_and_the_builtin_files() {
    let fds = super::compile_sources(&[
        (
            "a.proto",
            "syntax = \"proto3\"; import \"b.proto\"; message A { B b = 1; }",
        ),
        (
            "b.proto",
            "syntax = \"proto3\"; import \"google/protobuf/empty.proto\"; \
             message B { google.protobuf.Empty e = 1; }",
        ),
    ])
    .unwrap();
    let names: Vec<&str> = fds.file.iter().map(|f| f.name()).collect();
    assert_eq!(names, ["google/protobuf/empty.proto", "b.proto", "a.proto"]);
    assert_eq!(fds.file[2].message_type[0].field[0].type_name(), ".B");
}

#[test]
fn nesting_is_bounded() {
    let deep = |open: &str, close: &str, n: usize| format!("{}{}", open.repeat(n), close.repeat(n));
    let messages = format!("syntax = \"proto3\"; {}", deep("message M { ", "} ", 101));
    let err = super::compile_sources(&[("a.proto", &messages)]).unwrap_err();
    assert!(
        err.to_string().contains("nested more than 100 deep"),
        "{err}"
    );
    let ok = format!("syntax = \"proto3\"; {}", deep("message M { ", "} ", 100));
    super::compile_sources(&[("a.proto", &ok)]).unwrap();
    let text = format!(
        "syntax = \"proto2\"; import \"google/protobuf/descriptor.proto\"; \
         message R {{ optional R r = 1; }} \
         extend google.protobuf.FileOptions {{ optional R r = 5000; }} \
         option (r) = {{ {} }};",
        deep("r { ", "} ", 101)
    );
    let err = super::compile_sources(&[("a.proto", &text)]).unwrap_err();
    assert!(
        err.to_string().contains("nested more than 100 deep"),
        "{err}"
    );
    // The fuzz entry point takes anything.
    crate::fuzzing::proto_files(messages.as_bytes());
    crate::fuzzing::proto_files(b"\xff\0import \"a.proto\";\0");
}

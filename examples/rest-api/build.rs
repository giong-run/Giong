//! Embeds the files of `migrations/` in the binary, so the service applies
//! them at start wherever it runs, a container without the source included:
//! writes `$OUT_DIR/migrations.rs`, the list `src/migrations.rs` includes.

use std::path::Path;

fn main() {
    // Cargo runs this again when a file of migrations/ is added, changed or
    // removed, and only then.
    println!("cargo:rerun-if-changed=migrations");
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries {
            let path = entry.expect("reading migrations/").path();
            let file = path.file_name().unwrap().to_string_lossy().into_owned();
            if !file.ends_with(".sql") || !path.is_file() {
                continue;
            }
            let (version, name) = parse(&file).unwrap_or_else(|| {
                panic!(
                    "migrations/{file} is not named NNNN_name.sql: at least four digits, `_`, \
                     then lower-case letters, digits or `_` (giong db new <name> writes the next one)"
                )
            });
            files.push((version, name, file, path));
        }
    }
    files.sort();
    for pair in files.windows(2) {
        if pair[0].0 == pair[1].0 {
            panic!(
                "migrations/{} and migrations/{} have the same version: renumber the newer one",
                pair[0].2, pair[1].2
            );
        }
    }
    let mut code = String::from("&[\n");
    for (version, name, file, path) in &files {
        let path = path.to_str().expect("the project's path is UTF-8");
        code.push_str("    Migration { ");
        code.push_str(&format!(
            "version: {version}, name: {name:?}, file: {file:?}, sql: include_str!({path:?}) }},\n"
        ));
    }
    code.push(']');
    let out = Path::new(&std::env::var("OUT_DIR").unwrap()).join("migrations.rs");
    std::fs::write(out, code).expect("writing $OUT_DIR/migrations.rs");
}

/// `0002_add_age.sql` gives (2, "add_age"), by the rules of `giong db migrate`.
fn parse(file: &str) -> Option<(i64, String)> {
    let (digits, name) = file.strip_suffix(".sql")?.split_once('_')?;
    let digits_ok = (4..=18).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit());
    let name_ok = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    (digits_ok && name_ok).then(|| (digits.parse().unwrap(), name.to_string()))
}

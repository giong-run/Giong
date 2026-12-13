//! Every public async fn of the workspace's crates says in its documentation
//! whether it is cancel safe: a paragraph that starts with "Cancel safe" or
//! "Not cancel safe" (see docs/STABILITY.md, which counts it as part of the
//! API). Code written against the crates, by people or by agents, relies on
//! it when it puts a timeout or a `select` around a call.

use std::fs;
use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The lines of the doc comment right above line `at`, nearest first, read
/// past the attributes that stand between them. An attribute that rustfmt
/// wrapped over several lines is skipped whole: from its closing `)]` up to
/// the `#[` that opens it at the same indent. A `doc(hidden)` attribute counts
/// as an answer, since nobody is shown the function.
fn doc_above<'a>(lines: &[&'a str], at: usize) -> Vec<&'a str> {
    fn indent(line: &str) -> usize {
        line.len() - line.trim_start().len()
    }
    let mut doc = Vec::new();
    let mut i = at;
    while i > 0 {
        i -= 1;
        let above = lines[i].trim_start();
        if let Some(text) = above.strip_prefix("///") {
            doc.push(text.trim());
            continue;
        }
        let mut hidden = above.contains("doc(hidden)");
        if !above.starts_with("#[") {
            // Only the last line of a wrapped attribute may stand here.
            if above != ")]" {
                break;
            }
            let close = indent(lines[i]);
            let mut open = i;
            while open > 0 && indent(lines[open - 1]) > close && !lines[open - 1].trim().is_empty()
            {
                open -= 1;
                hidden |= lines[open].contains("doc(hidden)");
            }
            if open == 0 || indent(lines[open - 1]) != close {
                break;
            }
            open -= 1;
            if !lines[open].trim_start().starts_with("#[") {
                break;
            }
            hidden |= lines[open].contains("doc(hidden)");
            i = open;
        }
        if hidden {
            doc.push("Cancel safe (hidden)");
        }
    }
    doc
}

#[test]
fn the_doc_comment_is_found_above_attributes_of_any_shape() {
    let lines: Vec<&str> = "\
    }

    /// Reads into `buf`.
    ///
    /// Cancel safe: nothing is read when the future is dropped.
    #[cfg_attr(unix, doc = \"[`a`]: Self::a\")]
    #[cfg_attr(
        not(target_os = \"linux\"),
        doc = \"[`b`]: https://docs.rs/giong\"
    )]
    #[inline]
    pub async fn recv(&self) {}

    )]
    pub async fn after_a_stray_close(&self) {}

    #[cfg_attr(
        feature = \"unstable\",
        doc(hidden)
    )]
    pub async fn hidden(&self) {}
"
    .lines()
    .collect();
    let at = |name: &str| lines.iter().position(|l| l.contains(name)).unwrap();
    assert_eq!(
        doc_above(&lines, at("fn recv")),
        [
            "Cancel safe: nothing is read when the future is dropped.",
            "",
            "Reads into `buf`."
        ]
    );
    // A `)]` that closes no attribute ends the walk; the comment further up
    // belongs to another item.
    assert!(doc_above(&lines, at("fn after_a_stray_close")).is_empty());
    assert_eq!(doc_above(&lines, at("fn hidden")), ["Cancel safe (hidden)"]);
}

#[test]
fn every_public_async_fn_says_whether_it_is_cancel_safe() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    if !root.join("src").is_dir() {
        // The kernel jobs run the built test in a VM without the sources.
        return;
    }
    let mut dirs = vec![root.join("src")];
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with("giong-") && path.join("src").is_dir() {
            dirs.push(path.join("src"));
        }
    }
    let mut files = Vec::new();
    for dir in &dirs {
        rust_files(dir, &mut files);
    }
    let mut missing = Vec::new();
    let mut seen = 0;
    for file in &files {
        let text = fs::read_to_string(file).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if !line.trim_start().starts_with("pub async fn ") {
                continue;
            }
            let doc = doc_above(&lines, i);
            seen += 1;
            let says = doc
                .iter()
                .any(|l| l.starts_with("Cancel safe") || l.starts_with("Not cancel safe"));
            if !says {
                let at = file.strip_prefix(root).unwrap_or(file).display();
                missing.push(format!("{at}:{}: {}", i + 1, line.trim()));
            }
        }
    }
    if seen == 0 {
        // The published crate has no sibling crates and may lay out its
        // sources differently; nothing to check.
        return;
    }
    assert!(
        missing.is_empty(),
        "{} public async fns do not say whether they are cancel safe (start a paragraph of \
         their documentation with \"Cancel safe\" or \"Not cancel safe\", and say what a \
         dropped future leaves behind):\n{}",
        missing.len(),
        missing.join("\n")
    );
}

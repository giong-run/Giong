//! The file journal: what every journal must do, and what only a file has
//! to get right, as the public API shows it. Its format, its recovery and
//! what it does when a disk fails are tested in `src/file/tests.rs`.

mod common;

use std::path::PathBuf;

use common::suite::{builder, life, Place, LONG};
use giong_durable::file::FileJournal;
use giong_durable::Run;

/// A file in a directory of its own.
struct InFile {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Place for InFile {
    type J = FileJournal;
    const SHARED: bool = false;
    fn new(_: &str) -> Option<Self> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        Some(InFile { _dir: dir, path })
    }
    async fn journal(&self) -> FileJournal {
        FileJournal::open(&self.path).unwrap()
    }
}

suite!(InFile);

/// The file is free as soon as its engine was shut down and dropped: nothing
/// of either is left that ends a moment later.
#[test]
fn a_file_can_be_opened_again_after_a_shutdown() {
    let at = InFile::new("").unwrap();
    life(async {
        for n in 0..20u64 {
            let d = builder(&at)
                .await
                .workflow("w", async |_: &mut Run<FileJournal>, n: u64| Ok(n))
                .open()
                .await
                .unwrap();
            assert_eq!(d.call::<_, u64>("w", n, &n).await.unwrap(), n);
            d.shutdown(LONG).await.unwrap();
        }
    });
}

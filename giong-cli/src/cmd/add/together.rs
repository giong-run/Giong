//! Several files changed together, or none: `giong add` works out every
//! change first and then writes them all; when one cannot be written, the ones
//! before it are put back.
//!
//! Each file is written aside and renamed into place, so a reader (`giong
//! dev`, an editor) never sees half of one. A file that a link names is
//! changed where it is: the link stays a link.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::cmd::new::make_dirs;
use crate::code::Code;
use crate::report::Failure;

/// What is at a path, and where a change to it goes.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Found {
    Missing,
    /// The file, at the path a link names when there is one.
    File {
        real: PathBuf,
        text: String,
    },
    /// Something giong does not change, and why.
    Not(String),
}

/// What is at `path`. A link is followed inside `root` only: a cloned
/// repository can commit `.env -> ~/.bashrc`, and giong writes nothing out
/// there.
pub fn find(root: &Path, path: &Path) -> Found {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return match inside(root, path.parent().unwrap_or(root)) {
            true => Found::Missing,
            false => Found::Not("its folder is a link to a place outside the project".into()),
        };
    };
    let real = match fs::canonicalize(path) {
        Ok(real) => real,
        Err(e) => return Found::Not(format!("it cannot be read: {e}")),
    };
    if !inside(root, &real) {
        return Found::Not("it is a link to a file outside the project".into());
    }
    let real = if meta.file_type().is_symlink() {
        real
    } else {
        path.to_path_buf()
    };
    // A folder, or a named pipe: some password managers give `.env` as one, and
    // a file in its place would leave the passwords on the disk.
    if !real.is_file() {
        return Found::Not("it is not a file".into());
    }
    match fs::read_to_string(&real) {
        Ok(text) => Found::File { real, text },
        Err(e) => Found::Not(format!("it cannot be read: {e}")),
    }
}

/// Whether `path`, or the nearest folder above it that exists, is in `root`
/// once links are followed.
fn inside(root: &Path, path: &Path) -> bool {
    let Ok(root) = fs::canonicalize(root) else {
        return false;
    };
    path.ancestors()
        .find_map(|p| fs::canonicalize(p).ok())
        .is_some_and(|real| real.starts_with(&root))
}

/// One file to write.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Change {
    pub path: PathBuf,
    /// What it holds now; `None` for a new file.
    pub before: Option<String>,
    pub after: String,
}

/// The changes that were written, until the command is sure of them.
pub struct Written<'a> {
    changes: Vec<&'a Change>,
    folders: Vec<PathBuf>,
}

/// Where a file is written before it is renamed into place.
fn aside(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.{}", std::process::id()))
}

/// Writes `text` aside, with the permissions the file at `path` has.
fn stage(path: &Path, text: &str) -> io::Result<()> {
    let tmp = aside(path);
    let _ = fs::remove_file(&tmp);
    let old = fs::metadata(path).ok().map(|m| m.permissions());
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if old.is_some() {
        use std::os::unix::fs::OpenOptionsExt;
        // `.env` may hold a password: nobody else can read the copy before it
        // has the permissions of the file.
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(text.as_bytes())?;
    drop(file);
    match old {
        Some(old) => fs::set_permissions(&tmp, old),
        None => Ok(()),
    }
}

/// Whether the file is as `text` says it is (`None`: not there).
fn holds(path: &Path, text: Option<&str>) -> bool {
    match (fs::read(path), text) {
        (Ok(now), Some(text)) => now == text.as_bytes(),
        (Err(e), None) => e.kind() == io::ErrorKind::NotFound,
        _ => false,
    }
}

/// Writes every change, or none.
pub fn write(changes: &[Change]) -> Result<Written<'_>, Failure> {
    let mut written = Written {
        changes: Vec::new(),
        folders: Vec::new(),
    };
    let result = written.all(changes);
    for c in changes {
        // Gone already for each that was renamed into place.
        let _ = fs::remove_file(aside(&c.path));
    }
    match result {
        Ok(()) => Ok(written),
        Err((path, e)) => Err(written.undo(Failure::new(
            Code::WRITE_FAILED,
            format!("{} could not be written: {e}", path.display()),
            "check that you may write there and that the disk has space, then run the command \
             again",
        ))),
    }
}

impl<'a> Written<'a> {
    fn all(&mut self, changes: &'a [Change]) -> Result<(), (PathBuf, io::Error)> {
        for c in changes {
            let at = |e: io::Error| (c.path.clone(), e);
            if let Some(folder) = c.path.parent() {
                make_dirs(folder, &mut self.folders).map_err(at)?;
            }
            stage(&c.path, &c.after).map_err(at)?;
        }
        for c in changes {
            // A person's editor may have saved it since it was read.
            if !holds(&c.path, c.before.as_deref()) {
                let e = io::Error::other("it changed while giong add worked");
                return Err((c.path.clone(), e));
            }
            fs::rename(aside(&c.path), &c.path).map_err(|e| (c.path.clone(), e))?;
            self.changes.push(c);
        }
        Ok(())
    }

    /// Puts every file back as it was, and says so in `failure`, or names the
    /// ones that could not be.
    pub fn undo(self, mut failure: Failure) -> Failure {
        let mut left = Vec::new();
        for c in self.changes.iter().rev() {
            // One that somebody changed since keeps what they wrote.
            let back = if !holds(&c.path, Some(&c.after)) {
                Err(io::Error::other("it changed since"))
            } else {
                match &c.before {
                    Some(text) => {
                        stage(&c.path, text).and_then(|()| fs::rename(aside(&c.path), &c.path))
                    }
                    None => fs::remove_file(&c.path),
                }
            };
            if let Err(e) = back {
                let _ = fs::remove_file(aside(&c.path));
                left.push(format!("{} ({e})", c.path.display()));
            }
        }
        for folder in self.folders.iter().rev() {
            let _ = fs::remove_dir(folder);
        }
        failure.what.push_str(&if left.is_empty() {
            " (nothing was changed: the files are as they were)".to_string()
        } else {
            format!(
                "; these files were changed and could not be put back: {}",
                left.join(", ")
            )
        });
        failure
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("giong-add-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    fn change(path: PathBuf, before: Option<&str>, after: &str) -> Change {
        Change {
            path,
            before: before.map(String::from),
            after: after.into(),
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut all: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        all.sort();
        all
    }

    /// The last file cannot be written (its folder is a file): the ones
    /// before it, and the folders made for them, are as they were.
    #[test]
    fn a_change_that_fails_takes_the_others_back() {
        let dir = scratch("fails");
        fs::write(dir.join("Cargo.toml"), "old").unwrap();
        fs::write(dir.join("migrations"), "a file").unwrap();
        let changes = [
            change(dir.join("Cargo.toml"), Some("old"), "new"),
            change(dir.join("src/deep/users.rs"), None, "x"),
            change(dir.join("migrations/0001_init.sql"), None, "x"),
        ];
        let f = write(&changes).err().unwrap();
        assert_eq!(f.code, Code::WRITE_FAILED);
        assert!(f.what.contains("nothing was changed"), "{}", f.what);
        assert_eq!(names(&dir), ["Cargo.toml", "migrations"]);
        assert_eq!(fs::read_to_string(dir.join("Cargo.toml")).unwrap(), "old");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A file saved between the read and the write is the person's: it stays,
    /// and what was renamed before it goes back.
    #[test]
    fn a_file_that_changed_meanwhile_is_not_written_over() {
        let dir = scratch("meanwhile");
        fs::write(dir.join("a"), "a").unwrap();
        fs::write(dir.join("b"), "saved since").unwrap();
        let changes = [
            change(dir.join("a"), Some("a"), "a2"),
            change(dir.join("b"), Some("b"), "b2"),
        ];
        let f = write(&changes).err().unwrap();
        assert!(f.what.contains("changed while"), "{}", f.what);
        assert_eq!(fs::read_to_string(dir.join("a")).unwrap(), "a");
        assert_eq!(fs::read_to_string(dir.join("b")).unwrap(), "saved since");
        assert_eq!(names(&dir), ["a", "b"]);

        // The same after everything was written: undo leaves it and names it.
        let changes = [
            change(dir.join("a"), Some("a"), "a2"),
            change(dir.join("n/new"), None, "n"),
        ];
        let written = write(&changes).unwrap();
        fs::write(dir.join("a"), "theirs").unwrap();
        let f = written.undo(Failure::new(Code::MANIFEST_SHAPE, "no", "fix"));
        assert!(f.what.contains("could not be put back"), "{}", f.what);
        assert!(f.what.contains("changed since"), "{}", f.what);
        assert_eq!(fs::read_to_string(dir.join("a")).unwrap(), "theirs");
        assert_eq!(names(&dir), ["a", "b"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A link stays a link and the file it names is changed, with its
    /// permissions; a link out of the project is not followed.
    #[cfg(unix)]
    #[test]
    fn a_link_stays_a_link() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = scratch("links");
        let out = scratch("links-out");
        fs::create_dir_all(dir.join("shared")).unwrap();
        fs::write(dir.join("shared/env"), "A=1\n").unwrap();
        fs::set_permissions(dir.join("shared/env"), fs::Permissions::from_mode(0o640)).unwrap();
        symlink("shared/env", dir.join(".env")).unwrap();
        let Found::File { real, text } = find(&dir, &dir.join(".env")) else {
            panic!("the link was not followed");
        };
        assert_eq!(
            (real.as_path(), text.as_str()),
            (dir.join("shared/env").as_path(), "A=1\n")
        );
        let changes = [change(real, Some("A=1\n"), "A=1\nB=2\n")];
        write(&changes).unwrap();
        assert_eq!(
            fs::read_link(dir.join(".env")).unwrap(),
            Path::new("shared/env")
        );
        assert_eq!(fs::read_to_string(dir.join(".env")).unwrap(), "A=1\nB=2\n");
        let mode = fs::metadata(dir.join(".env")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        assert_eq!(names(&dir.join("shared")), ["env"]);

        fs::write(out.join("rc"), "x").unwrap();
        symlink(out.join("rc"), dir.join("away")).unwrap();
        symlink(&out, dir.join("folder")).unwrap();
        symlink(dir.join("nowhere"), dir.join("dangling")).unwrap();
        for path in ["away", "folder/rc", "folder/new.rs", "dangling"] {
            let found = find(&dir, &dir.join(path));
            assert!(matches!(found, Found::Not(_)), "{path}: {found:?}");
        }
        assert_eq!(find(&dir, &dir.join("a/b/new.rs")), Found::Missing);
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&out).unwrap();
    }
}

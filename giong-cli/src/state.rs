//! giong's own files in a project's `.giong/` folder, never through a link.
//!
//! The folder sits in a repository, and git checks out a committed symbolic
//! link as a link. Followed, `.giong/runner.log -> ~/.bashrc` would let a
//! hostile repository have `giong dev --background` truncate the target, and
//! `.giong/dev.log -> ~/.ssh/id_rsa` would let `giong dev logs` hand the key
//! to an agent. So `.giong` must be a real folder, and every file in it is
//! opened without following a link in its last component (O_NOFOLLOW on
//! Unix; on Windows the link itself is opened, and refused).
//!
//! Every read and write of a `.giong` file goes through here.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// `root/.giong`, unchecked.
pub fn dir(root: &Path) -> PathBuf {
    root.join(".giong")
}

/// `root/.giong`, made if missing; refused when it is a link or not a folder.
pub fn ensure(root: &Path) -> io::Result<PathBuf> {
    let dir = dir(root);
    fs::create_dir_all(root)?;
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    check_dir(&dir)?;
    Ok(dir)
}

/// Refuses a `.giong` that is a link, or something other than a folder. A
/// missing one is fine: there is nothing to follow.
pub fn check_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_symlink() => Err(link(dir)),
        Ok(m) if !m.is_dir() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a folder", dir.display()),
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn link(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{} is a symbolic link, which giong does not follow (it could name a file \
             outside the project); remove it, and giong writes its own files again",
            path.display()
        ),
    )
}

/// Refuses a link at any folder from `path`'s parent up to and including
/// the `.giong` folder it is in. A path outside `.giong` has no folder to
/// check: the project folder itself may be reached through a link.
fn check_folders(path: &Path) -> io::Result<()> {
    let inside = path
        .ancestors()
        .skip(1)
        .any(|a| a.file_name() == Some(".giong".as_ref()));
    if !inside {
        return Ok(());
    }
    for folder in path.ancestors().skip(1) {
        check_dir(folder)?;
        if folder.file_name() == Some(".giong".as_ref()) {
            break;
        }
    }
    Ok(())
}

/// Opens `path` (a file in a `.giong` folder) with `options`, refusing a
/// link at `path` or at a folder between it and `.giong`.
fn open(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    check_folders(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
        options.open(path).map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                link(path)
            } else {
                e
            }
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Opens a link itself rather than what it names, so a link that
        // appears after the check below is not followed either.
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(link(path));
        }
        let file = options.open(path)?;
        if file.metadata()?.file_type().is_symlink() {
            return Err(link(path));
        }
        Ok(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(link(path));
        }
        options.open(path)
    }
}

/// Whether a `.giong` file is there (a link counts: it is not followed).
pub fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Whether another giong left a request at `path` for the running `giong dev`:
/// a plain file. A repository can hold a folder of that name.
pub fn asked(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

/// Takes the request at `path`, and says whether there was one ([`asked`]).
/// One that cannot be removed is none: it would be a new one at every look.
pub fn take(path: &Path) -> bool {
    asked(path) && fs::remove_file(path).is_ok()
}

/// How long the names are looked for after the time of `.giong` was seen to
/// have changed: longer than the steps in which any file system keeps times
/// (two seconds on FAT), so that a file made after that gives another time.
const NEWS_FOR: Duration = Duration::from_secs(3);

/// Tells from the time that the system keeps with `.giong` whether a file may
/// have come into it. A `giong dev` that waits for a save looks for the
/// requests of other commands 40 times a second: this is one question to the
/// system instead of one for each of them. Not every file system keeps that
/// time, or at once, so the names are also looked for without asking here,
/// a few times a second.
pub struct News {
    dir: PathBuf,
    modified: Option<SystemTime>,
    since: Instant,
}

impl News {
    pub fn of(root: &Path) -> News {
        News {
            dir: dir(root),
            modified: None,
            since: Instant::now(),
        }
    }

    /// Whether something came lately, or may have.
    pub fn any(&mut self) -> bool {
        let modified = fs::metadata(&self.dir).and_then(|m| m.modified()).ok();
        if modified.is_none() || modified != self.modified {
            self.modified = modified;
            self.since = Instant::now();
        }
        self.since.elapsed() < NEWS_FOR
    }
}

/// Opens `path` for reading.
pub fn open_read(path: &Path) -> io::Result<File> {
    open(path, OpenOptions::new().read(true))
}

pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open(path, OpenOptions::new().read(true))?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub fn read_to_string(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    open(path, OpenOptions::new().read(true))?.read_to_string(&mut text)?;
    Ok(text)
}

/// Opens `path` for writing, emptied (made if missing).
pub fn create(path: &Path) -> io::Result<File> {
    open(
        path,
        OpenOptions::new().write(true).create(true).truncate(true),
    )
}

/// Replaces `path` in one step: written aside to a new file, then renamed
/// over it (a rename replaces a link; it does not follow it).
pub fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!("{name}.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let written = open(&tmp, OpenOptions::new().write(true).create_new(true))
        .and_then(|mut f| f.write_all(bytes));
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, path)
}

/// [`replace`] for a file that holds a password (`.giong/db.json`, `.env`):
/// owner-only on Unix from the moment it is made.
pub fn replace_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!("{name}.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = open(&tmp, &mut options).and_then(|mut f| f.write_all(bytes));
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, path)
}

/// Opens `path` for appending (made if missing).
pub fn append(path: &Path) -> io::Result<File> {
    open(path, OpenOptions::new().create(true).append(true))
}

/// Makes `root/.giong/<parts...>`, refusing any folder on the way that is a
/// link or not a folder.
pub fn ensure_sub(root: &Path, parts: &[&str]) -> io::Result<PathBuf> {
    let mut dir = ensure(root)?;
    for part in parts {
        dir.push(part);
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        check_dir(&dir)?;
    }
    Ok(dir)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("giong-state-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn a_file_that_came_is_news_and_a_quiet_folder_is_none() {
        let root = scratch("news");
        let dir = ensure(&root).unwrap();
        let mut news = News::of(&root);
        assert!(news.any());
        let quiet = |news: &mut News| news.since = Instant::now() - NEWS_FOR;
        quiet(&mut news);
        assert!(!news.any());
        for change in [
            &(|| fs::write(dir.join("wait"), "").unwrap()) as &dyn Fn(),
            &|| fs::remove_file(dir.join("wait")).unwrap(),
            &|| replace(&dir.join("restart"), b"giong db").unwrap(),
            &|| fs::remove_dir_all(&dir).unwrap(),
            &|| fs::create_dir(&dir).unwrap(),
        ] {
            // The system's clock for files goes on in steps.
            std::thread::sleep(Duration::from_millis(20));
            change();
            assert!(news.any());
            assert!(news.any(), "whoever asks next is told as well");
            quiet(&mut news);
            assert_eq!(news.any(), !dir.exists());
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn committed_links_are_not_followed() {
        let root = scratch("links");
        let secret = root.join("secret");
        fs::write(&secret, "do not touch").unwrap();
        let dir = ensure(&root).unwrap();
        for name in ["dev.log", "runner.log", "dev.json", "processes.json"] {
            symlink(&secret, dir.join(name)).unwrap();
            let path = dir.join(name);
            assert!(read(&path).is_err(), "{name} was read through a link");
            assert!(read_to_string(&path).is_err());
            assert!(create(&path).is_err(), "{name} was written through a link");
            assert!(exists(&path));
        }
        // A predictable aside name is replaced, not followed.
        symlink(
            &secret,
            dir.join(format!("dev.json.{}", std::process::id())),
        )
        .unwrap();
        fs::remove_file(dir.join("dev.json")).unwrap();
        replace(&dir.join("dev.json"), b"{}").unwrap();
        assert_eq!(fs::read_to_string(&secret).unwrap(), "do not touch");
        assert_eq!(read_to_string(&dir.join("dev.json")).unwrap(), "{}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_linked_state_folder_is_refused() {
        let root = scratch("dir");
        let elsewhere = root.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let project = root.join("project");
        fs::create_dir_all(&project).unwrap();
        symlink(&elsewhere, project.join(".giong")).unwrap();
        assert!(ensure(&project).is_err());
        assert!(create(&dir(&project).join("dev.log")).is_err());
        assert!(read(&dir(&project).join("dev.log")).is_err());
        assert!(fs::read_dir(&elsewhere).unwrap().next().is_none());
        // A file further down a linked .giong is refused too.
        fs::create_dir_all(elsewhere.join("bench")).unwrap();
        let nested = dir(&project).join("bench").join("service.log");
        assert!(create(&nested).is_err());
        assert!(read(&nested).is_err());
        assert!(fs::read_dir(elsewhere.join("bench"))
            .unwrap()
            .next()
            .is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn private_files_and_subfolders() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("private");
        let secret = root.join("secret");
        fs::write(&secret, "do not touch").unwrap();
        let dir = ensure(&root).unwrap();
        let db = dir.join("db.json");
        symlink(&secret, &db).unwrap();
        replace_private(&db, b"{}").unwrap();
        assert_eq!(fs::read_to_string(&secret).unwrap(), "do not touch");
        let mode = fs::metadata(&db).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // A linked folder further down is refused, not written through.
        let elsewhere = root.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        symlink(&elsewhere, dir.join("bench")).unwrap();
        assert!(ensure_sub(&root, &["bench", "bin"]).is_err());
        assert!(append(&dir.join("bench").join("service.log")).is_err());
        assert!(fs::read_dir(&elsewhere).unwrap().next().is_none());
        fs::remove_file(dir.join("bench")).unwrap();
        let bin = ensure_sub(&root, &["bench", "bin"]).unwrap();
        assert!(bin.is_dir());
        let _ = fs::remove_dir_all(&root);
    }
}

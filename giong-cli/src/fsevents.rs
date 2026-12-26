//! Change events from the system (macOS FSEvents), so `giong dev` sees a
//! save when it happens instead of at its next look at the files.
//!
//! Only the system's functions are here: what counts as a change, and what
//! is skipped, stays in `watch`, which looks at the files again after an
//! event (an event says where to look, never what changed). What an event's
//! flags mean is decided in plain functions, which the tests of every
//! platform run; the stream itself ([`Stream`]) is macOS only.
//!
//! With `devsock`, `inotify`, `noinherit`, `winproc` and `unixproc`, one of the
//! six modules of giong-cli that use `unsafe`; `[lints.rust] unsafe_code =
//! "deny"` keeps it to them.
#![allow(unsafe_code)]

use std::path::Path;

/// The flags of an event this module reads, with the values of Apple's
/// `FSEvents.h` (`kFSEventStreamEventFlag...`).
pub(crate) mod flag {
    pub const MUST_SCAN_SUBDIRS: u32 = 0x0000_0001;
    pub const USER_DROPPED: u32 = 0x0000_0002;
    pub const KERNEL_DROPPED: u32 = 0x0000_0004;
    pub const EVENT_IDS_WRAPPED: u32 = 0x0000_0008;
    pub const HISTORY_DONE: u32 = 0x0000_0010;
    pub const ROOT_CHANGED: u32 = 0x0000_0020;
    pub const MOUNT: u32 = 0x0000_0040;
    pub const UNMOUNT: u32 = 0x0000_0080;
    pub const ITEM_REMOVED: u32 = 0x0000_0200;
    pub const ITEM_RENAMED: u32 = 0x0000_0800;
    pub const ITEM_MODIFIED: u32 = 0x0000_1000;
    pub const ITEM_IS_FILE: u32 = 0x0001_0000;
    pub const ITEM_IS_DIR: u32 = 0x0002_0000;
    pub const ITEM_IS_SYMLINK: u32 = 0x0004_0000;
    pub const ITEM_CLONED: u32 = 0x0040_0000;
}

/// One event: the real path it is about (`/private/var` for `/var`, every
/// link resolved) and its flags. FSEvents joins the events of one path that
/// come close together, so the flags say what happened to it lately, not
/// what happened last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Event<'a> {
    pub path: &'a Path,
    pub flags: u32,
}

impl Event<'_> {
    fn any(&self, flags: u32) -> bool {
        self.flags & flags != 0
    }

    /// Events were lost, or a volume came or went: look at everything.
    /// (`HISTORY_DONE` never comes to a stream that starts now, and its path
    /// means nothing: if it does come, one look costs little.)
    pub fn everything(&self) -> bool {
        self.root_changed()
            || self.any(
                flag::USER_DROPPED
                    | flag::KERNEL_DROPPED
                    | flag::EVENT_IDS_WRAPPED
                    | flag::HISTORY_DONE
                    | flag::MOUNT
                    | flag::UNMOUNT,
            )
    }

    /// The watched directory itself was moved or deleted, or one above it.
    /// What is put at its path later raises no event on this stream.
    pub fn root_changed(&self) -> bool {
        self.any(flag::ROOT_CHANGED)
    }

    /// The event is about a directory: said so, or about everything below
    /// it (`MUST_SCAN_SUBDIRS`: its events were joined into one), or, with
    /// no kind of item named, about what the directory holds.
    pub fn is_dir(&self) -> bool {
        self.any(flag::ITEM_IS_DIR | flag::MUST_SCAN_SUBDIRS)
            || !self.any(flag::ITEM_IS_FILE | flag::ITEM_IS_SYMLINK)
    }

    /// The file is complete: closed after writing, moved into place (an
    /// editor's atomic save), cloned, or gone. The kernel raises the event
    /// for a changed content when the file that was written is closed, not
    /// at each write (`vn_close` in XNU's bsd/vfs/vfs_vnops.c), so a new file
    /// that is still being written has only its creation told.
    pub fn finished(&self) -> bool {
        self.any(flag::ITEM_MODIFIED | flag::ITEM_RENAMED | flag::ITEM_REMOVED | flag::ITEM_CLONED)
    }
}

#[cfg(target_os = "macos")]
pub(crate) use system::{network_filesystem, Stream};

#[cfg(target_os = "macos")]
mod system {
    use super::Event;
    use std::ffi::{c_char, c_void, CStr, CString, OsStr};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::sync::OnceLock;

    /// Core Foundation's `CFIndex`, a C `long`.
    type CFIndex = isize;
    /// A Core Foundation object: `CFStringRef`, `CFArrayRef`.
    type CFRef = *const c_void;
    /// `FSEventStreamRef`.
    type StreamRef = *mut c_void;
    /// `dispatch_queue_t`.
    type Queue = *mut c_void;

    /// `FSEventStreamCallback`.
    type Callback = extern "C" fn(
        stream: *const c_void,
        info: *mut c_void,
        count: usize,
        paths: *mut c_void,
        flags: *const u32,
        ids: *const u64,
    );

    /// `FSEventStreamContext`. (`FSEvents.h` packs it to 2 bytes, which
    /// changes nothing: every field is 8 bytes long.)
    #[repr(C)]
    struct StreamContext {
        version: CFIndex,
        info: *mut c_void,
        retain: *const c_void,
        release: *const c_void,
        copy_description: *const c_void,
    }

    /// Only events from now on (`kFSEventStreamEventIdSinceNow`).
    const SINCE_NOW: u64 = u64::MAX;
    /// The first event after a quiet time is delivered at once, not held
    /// back to be joined with the next ones.
    const CREATE_NO_DEFER: u32 = 0x0000_0002;
    /// The watched directory moving or going is an event too.
    const CREATE_WATCH_ROOT: u32 = 0x0000_0004;
    /// Events name the file, not only the directory it is in: the events of
    /// skipped files can then be told from the others.
    const CREATE_FILE_EVENTS: u32 = 0x0000_0010;

    /// The library that has the functions below, itself or in one it links.
    /// Since macOS 11 there is no file at this path: the loader knows the name.
    const LIBRARY: &CStr = c"/System/Library/Frameworks/CoreServices.framework/CoreServices";

    /// The functions of [`LIBRARY`] by name, looked up when the first stream
    /// starts. Linked, the library would be loaded at the start of every
    /// `giong` command (`giong version` took 2.05 ms for 1.42 on an M4), and
    /// only `giong dev` watches files.
    macro_rules! looked_up {
        ($($name:ident: fn($($arg:ident: $type:ty),* $(,)?) $(-> $result:ty)?;)*) => {
            #[allow(non_snake_case)]
            struct Library {
                /// `CFArrayCallBacks` for an array that keeps its objects
                /// alive; only its address is used.
                kCFTypeArrayCallBacks: *const c_void,
                $($name: unsafe extern "C" fn($($arg: $type),*) $(-> $result)?,)*
            }

            impl Library {
                fn load() -> Result<Library, String> {
                    // SAFETY: a NUL-terminated name, of a library of the
                    // system, which is never closed, so what is found in it
                    // stays. What it runs as it is loaded may set a variable
                    // of the environment (`__CF_USER_TEXT_ENCODING`, unless
                    // whoever started this process did), under the lock of
                    // the system's own functions and not of `std::env`:
                    // `giong dev` starts its first stream on the main thread,
                    // while it has no other.
                    let library = unsafe { libc::dlopen(LIBRARY.as_ptr(), libc::RTLD_LAZY) };
                    if library.is_null() {
                        return Err(loader_error());
                    }
                    let symbol = |name: &CStr| {
                        // SAFETY: the library just loaded, and a
                        // NUL-terminated name.
                        let found = unsafe { libc::dlsym(library, name.as_ptr()) };
                        if found.is_null() { Err(loader_error()) } else { Ok(found) }
                    };
                    Ok(Library {
                        kCFTypeArrayCallBacks: symbol(c"kCFTypeArrayCallBacks")?,
                        $($name: {
                            let name = concat!(stringify!($name), "\0");
                            let name = CStr::from_bytes_with_nul(name.as_bytes());
                            let found = symbol(name.expect("one NUL, at the end"))?;
                            // SAFETY: not null, and the address of the
                            // function of this name, whose signature in
                            // Apple's headers is the one given below.
                            unsafe {
                                std::mem::transmute::<
                                    *mut c_void,
                                    unsafe extern "C" fn($($arg: $type),*) $(-> $result)?,
                                >(found)
                            }
                        },)*
                    })
                }
            }
        };
    }

    looked_up! {
        CFStringCreateWithFileSystemRepresentation:
            fn(allocator: CFRef, path: *const c_char) -> CFRef;
        CFArrayCreate: fn(
            allocator: CFRef,
            values: *const CFRef,
            count: CFIndex,
            callbacks: *const c_void,
        ) -> CFRef;
        CFRelease: fn(object: CFRef);
        FSEventStreamCreate: fn(
            allocator: CFRef,
            callback: Callback,
            context: *mut StreamContext,
            paths: CFRef,
            since: u64,
            latency: f64,
            flags: u32,
        ) -> StreamRef;
        FSEventStreamSetDispatchQueue: fn(stream: StreamRef, queue: Queue);
        FSEventStreamStart: fn(stream: StreamRef) -> u8;
        FSEventStreamStop: fn(stream: StreamRef);
        FSEventStreamInvalidate: fn(stream: StreamRef);
        FSEventStreamRelease: fn(stream: StreamRef);
    }

    // SAFETY: addresses in a library that is never closed, all functions but
    // one, which is a constant; they may be used from every thread.
    unsafe impl Send for Library {}
    // SAFETY: as above.
    unsafe impl Sync for Library {}

    /// The library, loaded once.
    fn library() -> io::Result<&'static Library> {
        static LOADED: OnceLock<Result<Library, String>> = OnceLock::new();
        let loaded = LOADED.get_or_init(Library::load);
        loaded.as_ref().map_err(|why| io::Error::other(why.clone()))
    }

    /// What the loader says of its last failure on this thread.
    fn loader_error() -> String {
        // SAFETY: dlerror(3) takes nothing, and gives a string that lives
        // until the thread's next call of the loader, or NULL.
        let why = unsafe { libc::dlerror() };
        if why.is_null() {
            return "the system's file events could not be loaded".into();
        }
        // SAFETY: as above; copied here.
        let why = unsafe { CStr::from_ptr(why) };
        why.to_string_lossy().into_owned()
    }

    // libdispatch is part of libSystem, which every program links.
    extern "C" {
        fn dispatch_queue_create(label: *const c_char, attributes: *const c_void) -> Queue;
        fn dispatch_sync_f(queue: Queue, context: *mut c_void, work: extern "C" fn(*mut c_void));
        fn dispatch_release(object: *mut c_void);
    }

    /// A Core Foundation object this module made and has to release.
    struct Owned {
        object: CFRef,
        library: &'static Library,
    }

    impl Owned {
        /// `object`, a new one, or an error naming what could not be made.
        fn new(library: &'static Library, object: CFRef, what: &str) -> io::Result<Owned> {
            if object.is_null() {
                Err(io::Error::other(format!("macOS made no {what}")))
            } else {
                Ok(Owned { object, library })
            }
        }
    }

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: a live object with one reference that is ours, given
            // back once.
            unsafe { (self.library.CFRelease)(self.object) }
        }
    }

    /// What is told of the events, on the stream's own thread.
    type OnEvents = dyn Fn(&mut dyn Iterator<Item = Event<'_>>) + Send + Sync;

    /// What the callback is given a pointer to.
    struct Context {
        on_events: Box<OnEvents>,
    }

    /// An FSEvents stream over some directories and everything below them.
    /// Dropping it ends the events: once the drop returned, `on_events` is
    /// not running and will not run again.
    pub(crate) struct Stream {
        library: &'static Library,
        stream: StreamRef,
        started: bool,
        queue: Queue,
        /// From [`Box::into_raw`], shared with the callback for as long as
        /// the stream lives, and freed by [`Stream::drop`] after it.
        context: *mut Context,
    }

    // SAFETY: the pointers are used by `drop` alone, which may run on any
    // thread but the queue's own: it hands the stream to the queue, and
    // libdispatch's functions may be called from every thread. The context
    // is a boxed closure that is `Send` and `Sync`. (On Linux the watcher
    // can move to another thread too.)
    unsafe impl Send for Stream {}

    impl Stream {
        /// Starts to tell `on_events` of what changes under `dirs`, real
        /// paths ([`std::fs::canonicalize`]). It runs on a thread of the
        /// system, one call at a time, and must not drop the stream.
        pub fn start(
            dirs: &[PathBuf],
            on_events: impl Fn(&mut dyn Iterator<Item = Event<'_>>) + Send + Sync + 'static,
        ) -> io::Result<Stream> {
            let library = library()?;
            let paths = path_list(library, dirs)?;
            // SAFETY: a NUL-terminated name, copied; no attributes means a
            // serial queue.
            let queue =
                unsafe { dispatch_queue_create(c"run.giong.dev.files".as_ptr(), ptr::null()) };
            if queue.is_null() {
                return Err(io::Error::other("macOS made no dispatch queue"));
            }
            let context = Box::into_raw(Box::new(Context {
                on_events: Box::new(on_events),
            }));
            let mut stream_context = StreamContext {
                version: 0,
                info: context.cast(),
                retain: ptr::null(),
                release: ptr::null(),
                copy_description: ptr::null(),
            };
            // SAFETY: `paths` is an array of strings, and `stream_context` is
            // copied by the call. The latency of 0 asks for no wait to join
            // events: `watch` waits for the files to settle itself.
            let stream = unsafe {
                (library.FSEventStreamCreate)(
                    ptr::null(),
                    on_stream_events,
                    &mut stream_context,
                    paths.object,
                    SINCE_NOW,
                    0.0,
                    CREATE_NO_DEFER | CREATE_WATCH_ROOT | CREATE_FILE_EVENTS,
                )
            };
            if stream.is_null() {
                // SAFETY: the queue and the context made above; without a
                // stream nothing else knows of them.
                unsafe {
                    dispatch_release(queue);
                    drop(Box::from_raw(context));
                }
                return Err(io::Error::other("macOS made no FSEvents stream"));
            }
            // SAFETY: a live stream and a live queue.
            unsafe { (library.FSEventStreamSetDispatchQueue)(stream, queue) };
            let mut made = Stream {
                library,
                stream,
                started: false,
                queue,
                context,
            };
            // SAFETY: a live stream with a queue to run on.
            made.started = unsafe { (library.FSEventStreamStart)(stream) } != 0;
            if !made.started {
                return Err(io::Error::other("the FSEvents stream did not start"));
            }
            Ok(made)
        }
    }

    impl Drop for Stream {
        fn drop(&mut self) {
            // SAFETY: no callback may run once the context is freed. The
            // stream delivers its events on `queue`, a serial queue that is
            // ours alone: it runs one thing at a time, in the order they
            // were handed to it, and `dispatch_sync_f` returns when what it
            // handed over has run. So no callback is running while `close`
            // runs there, and `close` takes the stream off the queue, after
            // which nothing new is handed to it. A callback handed over
            // while `close` ran (events that were pending already) comes
            // before `nothing`, whose return is therefore the end of the
            // last one. Neither call can wait for itself: the queue runs
            // nothing else but the callback, which does not drop the stream
            // (`start` asks for that). Only then is the context freed, once,
            // and the one reference to the queue given back; the system
            // keeps the queue for as long as it still needs it.
            unsafe {
                dispatch_sync_f(self.queue, ptr::from_mut(self).cast(), close);
                dispatch_sync_f(self.queue, ptr::null_mut(), nothing);
                drop(Box::from_raw(self.context));
                dispatch_release(self.queue);
            }
        }
    }

    /// Run on a serial queue, it says that what came before it is done.
    extern "C" fn nothing(_: *mut c_void) {}

    /// Ends the stream of a [`Stream`], on its own queue.
    extern "C" fn close(of: *mut c_void) {
        // SAFETY: the `Stream` whose drop waits for this call to return, and
        // does nothing else with it meanwhile.
        let of = unsafe { &*of.cast::<Stream>() };
        // SAFETY: a live stream, which is not used again. Only one that
        // started may be stopped; it has a queue, which invalidating asks for.
        unsafe {
            if of.started {
                (of.library.FSEventStreamStop)(of.stream);
            }
            (of.library.FSEventStreamInvalidate)(of.stream);
            (of.library.FSEventStreamRelease)(of.stream);
        }
    }

    /// The `CFArray` of `CFString`s that names `dirs`.
    fn path_list(library: &'static Library, dirs: &[PathBuf]) -> io::Result<Owned> {
        let mut names = Vec::new();
        for dir in dirs {
            let path = CString::new(dir.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a NUL in the path"))?;
            // SAFETY: the default allocator (NULL) and a NUL-terminated path
            // that outlives the call, which copies it.
            let name = unsafe {
                (library.CFStringCreateWithFileSystemRepresentation)(ptr::null(), path.as_ptr())
            };
            names.push(Owned::new(library, name, "string of the path")?);
        }
        let values: Vec<CFRef> = names.iter().map(|n| n.object).collect();
        // SAFETY: `values` holds as many live objects as is said, and the
        // array takes a reference of its own to each.
        let paths = unsafe {
            (library.CFArrayCreate)(
                ptr::null(),
                values.as_ptr(),
                values.len() as CFIndex,
                library.kCFTypeArrayCallBacks,
            )
        };
        Owned::new(library, paths, "list of paths")
    }

    extern "C" fn on_stream_events(
        _stream: *const c_void,
        info: *mut c_void,
        count: usize,
        paths: *mut c_void,
        flags: *const u32,
        _ids: *const u64,
    ) {
        // SAFETY: the context given to `FSEventStreamCreate`, shared and
        // never changed, which outlives every callback ([`Stream::drop`]).
        let context = unsafe { &*info.cast::<Context>() };
        let paths = paths.cast::<*const c_char>();
        let mut events = (0..count).map(|i| {
            // SAFETY: without `UseCFTypes` the paths are an array of `count`
            // C strings, beside an array of as many flags; both live until
            // this function returns, and the events borrow from them no
            // longer than the call below.
            let (path, flags) = unsafe { (CStr::from_ptr(*paths.add(i)), *flags.add(i)) };
            Event {
                path: Path::new(OsStr::from_bytes(path.to_bytes())),
                flags,
            }
        });
        // A panic must not unwind into the system's code. `watch` learns of
        // it by the lock the panic poisoned, and goes on by polling. What
        // the panic carried is leaked: dropping it could panic again.
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| (context.on_events)(&mut events))) {
            std::mem::forget(panic);
        }
    }

    /// The kind of file system `path` is on, when it is not a local one
    /// (NFS, SMB, WebDAV...): its files can change on another machine without
    /// an event here.
    pub(crate) fn network_filesystem(path: &Path) -> Option<String> {
        let c = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: an all-zero `statfs` is a valid value.
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: a NUL-terminated path and a `statfs` to fill, both
        // outliving the call.
        if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        if st.f_flags & libc::MNT_LOCAL as u32 != 0 {
            return None;
        }
        // SAFETY: the kernel ends the name with a NUL within the field.
        let name = unsafe { CStr::from_ptr(st.f_fstypename.as_ptr()) };
        Some(name.to_string_lossy().into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(flags: u32) -> Event<'static> {
        Event {
            path: Path::new("/p/src/main.rs"),
            flags,
        }
    }

    #[test]
    fn flags_say_what_an_event_is_about() {
        // A save of a file: created and written, joined into one event.
        let save = event(0x100 | flag::ITEM_MODIFIED | flag::ITEM_IS_FILE);
        assert!(save.finished() && !save.is_dir());
        assert!(!save.everything() && !save.root_changed());
        // A new file that is still being written has only its creation told.
        assert!(!event(0x100 | flag::ITEM_IS_FILE).finished());
        // New times or a new mode (`touch`, `chmod`) say nothing of what a
        // file holds.
        assert!(!event(0x400 | flag::ITEM_IS_FILE).finished());
        for done in [flag::ITEM_RENAMED, flag::ITEM_REMOVED, flag::ITEM_CLONED] {
            assert!(event(done | flag::ITEM_IS_FILE).finished(), "{done:#x}");
        }
        assert!(!event(flag::ITEM_RENAMED | flag::ITEM_IS_SYMLINK).is_dir());
        // A directory: named as one, everything below it, or, with nothing
        // named, what it holds.
        assert!(event(0x100 | flag::ITEM_IS_DIR).is_dir());
        assert!(event(flag::MUST_SCAN_SUBDIRS).is_dir());
        assert!(event(0).is_dir());
        // Events joined below one directory are no reason to look at all.
        assert!(!event(flag::MUST_SCAN_SUBDIRS).everything());
        for lost in [
            flag::MUST_SCAN_SUBDIRS | flag::USER_DROPPED,
            flag::MUST_SCAN_SUBDIRS | flag::KERNEL_DROPPED,
            flag::EVENT_IDS_WRAPPED,
            flag::HISTORY_DONE,
            flag::ROOT_CHANGED,
            flag::MOUNT,
            flag::UNMOUNT,
        ] {
            assert!(event(lost).everything(), "{lost:#x}");
            assert_eq!(event(lost).root_changed(), lost == flag::ROOT_CHANGED);
        }
    }

    /// The processor time this process has used.
    #[cfg(unix)]
    fn cpu() -> std::time::Duration {
        // SAFETY: an all-zero `rusage` is a valid value.
        let mut used: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: a `rusage` to fill, which outlives the call.
        assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut used) }, 0);
        [used.ru_utime, used.ru_stime]
            .iter()
            .map(|t| std::time::Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000))
            .sum()
    }

    /// Prints what watching costs on this machine and how soon a save is
    /// seen, with what the system has for events:
    /// `cargo test --release -p giong-cli --bin giong measure_the_watcher --
    /// --ignored --nocapture`, and with `GIONG_DEV_WATCH=poll` without them.
    #[cfg(unix)]
    #[test]
    #[ignore = "prints measurements for a person to read, checks nothing"]
    fn measure_the_watcher() {
        use crate::watch::{Snapshot, Watcher, POLL};
        use std::fs;
        use std::path::PathBuf;
        use std::sync::mpsc::channel;
        use std::time::{Duration, Instant};

        /// A project of `files` files, 20 to a directory.
        fn project(files: usize) -> PathBuf {
            let d = std::env::temp_dir().join(format!("giong-measure-{files}"));
            let _ = fs::remove_dir_all(&d);
            for i in 0..files {
                let dir = d.join(format!("src/m{}", i / 20));
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join(format!("f{i}.rs")), "// a file\n").unwrap();
            }
            d
        }
        fn spread(mut all: Vec<Duration>) -> String {
            all.sort();
            let ms = |d: Duration| format!("{:.2}", d.as_secs_f64() * 1e3);
            format!(
                "median {} ms, fastest {}, slowest {}",
                ms(all[all.len() / 2]),
                ms(all[0]),
                ms(all[all.len() - 1])
            )
        }

        for files in [50, 1_000, 10_000] {
            let d = project(files);
            let looks = (0..21).map(|_| {
                let start = Instant::now();
                assert_eq!(Snapshot::take(std::slice::from_ref(&d)).files.len(), files);
                start.elapsed()
            });
            println!("a look at {files} files: {}", spread(looks.collect()));
            if files > 50 {
                fs::remove_dir_all(&d).unwrap();
            }
        }

        let d = project(50);
        let mut w = Watcher::new(vec![d.clone()]);
        println!("watching by {} {:?}", w.mode(), w.take_notes());
        // Saves at moments spread over the pause between two looks.
        let (go, asked) = channel::<u32>();
        let (saved, saves) = channel();
        let file = d.join("src/m0/f0.rs");
        let writer = std::thread::spawn(move || {
            for i in asked {
                std::thread::sleep(Duration::from_millis(u64::from(300 + i * 37 % 250)));
                let at = Instant::now();
                fs::write(&file, format!("// save {i}\n")).unwrap();
                saved.send(at).unwrap();
            }
        });
        let (mut seen, mut settled) = (Vec::new(), Vec::new());
        for i in 0..40 {
            go.send(1_000 + i).unwrap();
            let mut told = None;
            while w
                .next_with(POLL, &mut || {
                    told.get_or_insert_with(Instant::now);
                })
                .is_none()
            {}
            let end = Instant::now();
            let at = saves.recv().unwrap();
            seen.push(told.unwrap() - at);
            settled.push(end - at);
        }
        println!("from a save to the change seen: {}", spread(seen));
        println!("from a save to the files settled: {}", spread(settled));

        let ten = Duration::from_secs(10);
        let (start, used, looks) = (Instant::now(), cpu(), w.looks);
        while start.elapsed() < ten {
            assert!(w.next(POLL).is_none());
        }
        println!(
            "10 s with nothing to see: {:?} of processor time, {} looks",
            cpu() - used,
            w.looks - looks
        );

        // What a build does: thousands of files under target.
        let builder = std::thread::spawn({
            let target = d.join("target/debug/deps");
            move || {
                fs::create_dir_all(&target).unwrap();
                let object = vec![7; 10_000];
                for i in 0..10_000 {
                    fs::write(target.join(format!("{i}.o")), &object).unwrap();
                }
            }
        });
        let (start, looks) = (Instant::now(), w.looks);
        while !builder.is_finished() {
            assert!(w.next(POLL).is_none());
        }
        let took = start.elapsed();
        println!(
            "10,000 files written under target in {took:?}: {} looks",
            w.looks - looks
        );
        builder.join().unwrap();
        drop(go);
        writer.join().unwrap();
        fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(target_os = "macos")]
    mod stream {
        use super::super::*;
        use std::fs;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::mpsc::{channel, Receiver};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        /// A new directory, by its real path.
        fn directory(name: &str) -> PathBuf {
            let d = std::env::temp_dir().join(format!("giong-cli-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            fs::canonicalize(&d).unwrap()
        }

        fn wait_for(
            events: &Receiver<(PathBuf, u32)>,
            what: &str,
            wanted: impl Fn(&Event<'_>) -> bool,
        ) {
            let start = Instant::now();
            let mut all = Vec::new();
            loop {
                let left = Duration::from_secs(20).saturating_sub(start.elapsed());
                let Ok((path, flags)) = events.recv_timeout(left) else {
                    panic!("no event for {what}: {all:?}");
                };
                if wanted(&Event { path: &path, flags }) {
                    return;
                }
                all.push((path, format!("{flags:#x}")));
            }
        }

        #[test]
        fn a_write_a_rename_and_a_new_directory_raise_events() {
            let d = directory("fsevents");
            let (tell, events) = channel();
            let tell = Mutex::new(tell);
            let stream = Stream::start(std::slice::from_ref(&d), move |events| {
                for e in events {
                    let _ = tell.lock().unwrap().send((e.path.to_path_buf(), e.flags));
                }
            })
            .unwrap();

            fs::write(d.join("main.rs"), "fn main() {}").unwrap();
            wait_for(&events, "a write", |e| {
                e.path == d.join("main.rs") && e.finished() && !e.is_dir()
            });
            // An editor's atomic save: written aside, then renamed over.
            fs::write(d.join(".main.rs.tmp"), "fn main() { }").unwrap();
            fs::rename(d.join(".main.rs.tmp"), d.join("main.rs")).unwrap();
            wait_for(&events, "a rename", |e| {
                e.path == d.join("main.rs") && e.flags & flag::ITEM_RENAMED != 0
            });
            fs::create_dir(d.join("sub")).unwrap();
            wait_for(&events, "a new directory", |e| {
                e.path == d.join("sub") && e.is_dir()
            });
            // A file in it needs nothing more: one stream sees all below.
            fs::write(d.join("sub/a.rs"), "").unwrap();
            wait_for(&events, "a file in it", |e| e.path == d.join("sub/a.rs"));
            // The watched directory itself goes.
            fs::rename(&d, d.with_extension("moved")).unwrap();
            wait_for(&events, "the root's move", |e| e.root_changed());
            drop(stream);
            fs::remove_dir_all(d.with_extension("moved")).unwrap();
        }

        /// A content is told once the file is closed, which is what
        /// [`Event::finished`] rests on: a file held open has only its
        /// creation told, and its writes when it closes.
        #[test]
        fn a_file_held_open_is_finished_when_it_closes() {
            use std::io::Write;
            let d = directory("fsevents-open");
            let (tell, events) = channel();
            let tell = Mutex::new(tell);
            let _stream = Stream::start(std::slice::from_ref(&d), move |events| {
                for e in events {
                    let _ = tell.lock().unwrap().send((e.path.to_path_buf(), e.flags));
                }
            })
            .unwrap();
            let open = d.join("open.txt");
            let mut f = fs::File::create(&open).unwrap();
            f.write_all(b"a line").unwrap();
            // The event of a file written after it: had the write above
            // raised one of its own, it would have come before.
            fs::write(d.join("after.txt"), "x").unwrap();
            wait_for(&events, "the later file", |e| {
                assert!(
                    e.path != open || !e.finished(),
                    "told as complete while open: {e:?}"
                );
                e.path == d.join("after.txt") && e.finished()
            });
            drop(f);
            wait_for(&events, "the close", |e| e.path == open && e.finished());
            fs::remove_dir_all(&d).unwrap();
        }

        /// Streams dropped while events pour in: once a drop returned, the
        /// function that takes the events is not running, does not run
        /// again, and is freed with all it held.
        #[test]
        fn no_event_is_told_after_the_drop() {
            let d = directory("fsevents-drop");
            let done = Arc::new(AtomicBool::new(false));
            let writer = std::thread::spawn({
                let (d, done) = (d.clone(), done.clone());
                move || {
                    for i in 0u64.. {
                        if done.load(Ordering::Relaxed) {
                            return;
                        }
                        fs::write(d.join(format!("{}.rs", i % 64)), i.to_string()).unwrap();
                    }
                }
            });
            let late = Arc::new(AtomicUsize::new(0));
            for round in 0..50 {
                let calls = Arc::new(AtomicUsize::new(0));
                let ended = Arc::new(AtomicBool::new(false));
                let stream = Stream::start(std::slice::from_ref(&d), {
                    let (calls, ended, late) = (calls.clone(), ended.clone(), late.clone());
                    move |events| {
                        let n = events.count();
                        // Long enough for a drop to fall into a call.
                        std::thread::sleep(Duration::from_micros(200));
                        if ended.load(Ordering::SeqCst) {
                            late.fetch_add(1, Ordering::SeqCst);
                        }
                        calls.fetch_add(n, Ordering::SeqCst);
                    }
                })
                .unwrap();
                let start = Instant::now();
                while calls.load(Ordering::SeqCst) == 0 {
                    assert!(
                        start.elapsed() < Duration::from_secs(20),
                        "round {round}: no event"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                drop(stream);
                ended.store(true, Ordering::SeqCst);
                assert_eq!(Arc::strong_count(&calls), 1, "round {round}: not freed");
            }
            done.store(true, Ordering::Relaxed);
            writer.join().unwrap();
            assert_eq!(late.load(Ordering::SeqCst), 0);
            fs::remove_dir_all(&d).unwrap();
        }

        /// A panic stays in the function that takes the events: the process
        /// lives, and the stream can still be dropped.
        #[test]
        fn a_panic_does_not_reach_the_system() {
            let d = directory("fsevents-panic");
            let (tell, told) = channel();
            let tell = Mutex::new(tell);
            let stream = Stream::start(std::slice::from_ref(&d), move |_| {
                let _ = tell.lock().unwrap().send(());
                panic!("a panic this test asks for");
            })
            .unwrap();
            fs::write(d.join("a.rs"), "").unwrap();
            told.recv_timeout(Duration::from_secs(20)).unwrap();
            drop(stream);
            fs::remove_dir_all(&d).unwrap();
        }

        /// What this program links is loaded by every `giong` command, however
        /// short: the names of those libraries are at the start of its file.
        #[test]
        fn the_library_is_not_linked() {
            use std::io::Read;
            let program = fs::File::open(std::env::current_exe().unwrap()).unwrap();
            let mut start = Vec::new();
            program.take(1 << 16).read_to_end(&mut start).unwrap();
            let links = |name: &str| start.windows(name.len()).any(|w| w == name.as_bytes());
            assert!(links("/usr/lib/libSystem.B.dylib"));
            for framework in ["CoreServices", "CoreFoundation"] {
                let name = format!("{framework}.framework/Versions/A/{framework}");
                assert!(!links(&name), "{framework}");
            }
        }

        #[test]
        fn a_local_directory_is_not_on_a_network() {
            assert_eq!(network_filesystem(&std::env::temp_dir()), None);
            assert_eq!(network_filesystem(Path::new("/no/such/path")), None);
        }
    }
}

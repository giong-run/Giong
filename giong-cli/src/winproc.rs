//! The parent and the program of a process on Windows, from a Toolhelp32
//! snapshot, the identity and link count of a file, a directory that the
//! search index leaves out, and a console that shows colours.
//!
//! `giong dev status` and `stop` trust a service pid from `.giong/dev.json`
//! only when the verified runner is its parent; Windows offers no command
//! that tells a parent quickly, so this asks the system directly (#385), and
//! for the program too, which would take a start of `tasklist` (#1220).
//! The build store (src/store.rs) needs to know which files are hard links
//! of one another, which std tells only on Unix. A target directory that giong
//! makes in cargo's place (src/build.rs) is left out of the search index, as
//! cargo's own are; std sets no attribute but "read-only". `giong dev` (src/term.rs)
//! writes escape sequences, which a console shows only when asked to.
//!
//! `[lints.rust]` in Cargo.toml lists the modules that may use `unsafe`.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::path::Path;

const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;

/// PROCESSENTRY32W, laid out as in tlhelp32.h.
#[repr(C)]
struct ProcessEntry {
    size: u32,
    usage: u32,
    process_id: u32,
    default_heap_id: usize,
    module_id: u32,
    threads: u32,
    parent_process_id: u32,
    priority_class_base: i32,
    flags: u32,
    exe_file: [u16; 260],
}

// The size the system checks in `size`: 568 bytes on 64-bit Windows, 556 on
// 32-bit.
const _: () = assert!(
    std::mem::size_of::<ProcessEntry>()
        == if cfg!(target_pointer_width = "64") {
            568
        } else {
            556
        }
);

#[link(name = "kernel32")]
extern "system" {
    fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> *mut c_void;
    fn Process32FirstW(snapshot: *mut c_void, entry: *mut ProcessEntry) -> i32;
    fn Process32NextW(snapshot: *mut c_void, entry: *mut ProcessEntry) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn GetFileAttributesW(path: *const u16) -> u32;
    fn SetFileAttributesW(path: *const u16, attributes: u32) -> i32;
    fn GetFileInformationByHandle(file: *mut c_void, info: *mut FileInformation) -> i32;
    fn GetConsoleMode(console: *mut c_void, mode: *mut u32) -> i32;
    fn SetConsoleMode(console: *mut c_void, mode: u32) -> i32;
    fn GetConsoleScreenBufferInfo(console: *mut c_void, info: *mut ScreenBuffer) -> i32;
}

/// Has the search index leave out what is made in `dir` from now on. It is
/// for speed alone, so nothing is said where the file system refuses it.
pub fn leave_out_of_index(dir: &Path) {
    use std::os::windows::ffi::OsStrExt;
    const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;
    const FILE_ATTRIBUTE_NOT_CONTENT_INDEXED: u32 = 0x2000;
    let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: `path` ends with a zero and lives through both calls, which
    // only read it.
    unsafe {
        let now = GetFileAttributesW(path.as_ptr());
        if now != INVALID_FILE_ATTRIBUTES {
            SetFileAttributesW(path.as_ptr(), now | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED);
        }
    }
}

/// CONSOLE_SCREEN_BUFFER_INFO, laid out as in wincon.h.
#[repr(C)]
#[derive(Default)]
struct ScreenBuffer {
    size: [i16; 2],
    cursor: [i16; 2],
    attributes: u16,
    /// Left, top, right and bottom of what the window shows.
    window: [i16; 4],
    largest: [i16; 2],
}

const _: () = assert!(std::mem::size_of::<ScreenBuffer>() == 22);

/// A console asked to show escape sequences, and the mode it had before.
pub struct Console {
    /// The handle, as a number: this process keeps it open to its end, and
    /// any of its threads may use it.
    handle: usize,
    before: u32,
}

impl Console {
    pub fn of_stdout() -> Option<Console> {
        use std::os::windows::io::AsRawHandle;
        Console::ask(std::io::stdout().as_raw_handle().cast())
    }

    pub fn of_stderr() -> Option<Console> {
        use std::os::windows::io::AsRawHandle;
        Console::ask(std::io::stderr().as_raw_handle().cast())
    }

    /// None when `handle` is no console (a terminal of MSYS is a pipe), or
    /// one of a Windows that knows no escape sequences.
    fn ask(handle: *mut c_void) -> Option<Console> {
        const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
        const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
        let mut before = 0;
        // SAFETY: the handle is this process's own standard handle, open
        // until it ends, and `before` is a live u32. On a handle that is no
        // console both calls fail and change nothing.
        let ok = unsafe {
            GetConsoleMode(handle, &mut before) != 0
                && SetConsoleMode(
                    handle,
                    before | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING,
                ) != 0
        };
        ok.then_some(Console {
            handle: handle as usize,
            before,
        })
    }

    /// Gives the console the mode it had.
    pub fn restore(&self) {
        // SAFETY: as in `ask`.
        unsafe {
            SetConsoleMode(self.handle as *mut c_void, self.before);
        }
    }
}

/// How many columns the console on standard error shows.
pub fn terminal_columns() -> Option<usize> {
    use std::os::windows::io::AsRawHandle;
    let mut info = ScreenBuffer::default();
    // SAFETY: the handle is this process's own standard error, and `info` a
    // live, writable CONSOLE_SCREEN_BUFFER_INFO that the call fills.
    let ok = unsafe {
        GetConsoleScreenBufferInfo(std::io::stderr().as_raw_handle().cast(), &mut info) != 0
    };
    let [left, _, right, _] = info.window;
    usize::try_from(i32::from(right) - i32::from(left) + 1)
        .ok()
        .filter(|_| ok)
}

/// BY_HANDLE_FILE_INFORMATION, laid out as in fileapi.h.
#[repr(C)]
#[derive(Default)]
struct FileInformation {
    attributes: u32,
    creation_time: [u32; 2],
    last_access_time: [u32; 2],
    last_write_time: [u32; 2],
    volume_serial_number: u32,
    file_size_high: u32,
    file_size_low: u32,
    number_of_links: u32,
    file_index_high: u32,
    file_index_low: u32,
}

const _: () = assert!(std::mem::size_of::<FileInformation>() == 52);

/// The volume and file index of `path` (what an inode is on Unix) and how
/// many hard links it has; `None` when the system does not say.
pub fn file_id(path: &std::path::Path) -> Option<crate::store::FileId> {
    use std::os::windows::io::AsRawHandle;
    let file = std::fs::File::open(path).ok()?;
    let mut info = FileInformation::default();
    // SAFETY: the handle belongs to `file`, open for the whole call; `info`
    // is a live, writable BY_HANDLE_FILE_INFORMATION the call fills.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), &mut info) };
    (ok != 0).then(|| crate::store::FileId {
        dev: u64::from(info.volume_serial_number),
        ino: (u64::from(info.file_index_high) << 32) | u64::from(info.file_index_low),
        links: u64::from(info.number_of_links),
    })
}

/// The parent of `pid`, or `None` when `pid` does not run or the system
/// does not say.
pub fn parent(pid: u64) -> Option<u64> {
    entry(pid).map(|e| u64::from(e.parent_process_id))
}

/// The file name of the program `pid` runs, the same as `tasklist` tells;
/// `None` when `pid` does not run or the system does not say.
pub fn program_name(pid: u64) -> Option<String> {
    let name = entry(pid)?.exe_file;
    let end = name.iter().position(|c| *c == 0).unwrap_or(name.len());
    Some(String::from_utf16_lossy(&name[..end]))
}

/// What a snapshot of the processes that run says of `pid`.
fn entry(pid: u64) -> Option<ProcessEntry> {
    let pid = u32::try_from(pid).ok()?;
    // SAFETY: CreateToolhelp32Snapshot takes no pointers; the handle it
    // returns is checked against INVALID_HANDLE_VALUE (and null) before use
    // and closed exactly once below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut entry = ProcessEntry {
        size: std::mem::size_of::<ProcessEntry>() as u32,
        usage: 0,
        process_id: 0,
        default_heap_id: 0,
        module_id: 0,
        threads: 0,
        parent_process_id: 0,
        priority_class_base: 0,
        flags: 0,
        exe_file: [0; 260],
    };
    let mut found = false;
    // SAFETY: `snapshot` is a valid snapshot handle and `entry` a live,
    // writable PROCESSENTRY32W whose `size` field holds its size, as the
    // functions require; they write only within it.
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while more {
        if entry.process_id == pid {
            found = true;
            break;
        }
        // SAFETY: as for Process32FirstW above.
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    // SAFETY: `snapshot` is valid and not used after this.
    unsafe {
        CloseHandle(snapshot);
    }
    found.then_some(entry)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_child_has_this_process_as_its_parent() {
        // Not from a shell, which would leave it behind when it is killed.
        let mut child = std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = u64::from(child.id());
        let (parent, name) = (super::parent(pid), super::program_name(pid));
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(parent, Some(u64::from(std::process::id())));
        let name = name.unwrap_or_default();
        assert!(name.eq_ignore_ascii_case("ping.exe"), "{name}");
        // It has ended, though `child` holds a handle to it still. The system
        // lists it until its last thread is gone, a moment after `wait`.
        let since = std::time::Instant::now();
        while super::program_name(pid).is_some() {
            assert!(since.elapsed().as_secs() < 30, "still listed");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(super::parent(u64::from(u32::MAX - 3)), None);
    }
}

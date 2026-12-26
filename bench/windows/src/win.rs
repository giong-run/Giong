//! What the benchmark asks Windows for: CPU use, pinning, hard closes.

use std::net::TcpStream;
use std::os::windows::io::AsRawSocket;

use windows_sys::Win32::Foundation::{FILETIME, HANDLE};
use windows_sys::Win32::Networking::WinSock::{setsockopt, LINGER, SOL_SOCKET, SO_LINGER};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, SetProcessAffinityMask,
};
use windows_sys::Win32::System::WindowsProgramming::QueryProcessCycleTime;

/// The CPU a process has used so far.
#[derive(Clone, Copy, Default)]
pub struct Cpu {
    pub cycles: u64,
    /// Nanoseconds, counted in clock ticks of 15.6 ms.
    pub kernel: u64,
    pub user: u64,
}

impl Cpu {
    pub fn of(process: HANDLE) -> Self {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut a, mut b, mut kernel, mut user) = (zero, zero, zero, zero);
        let mut cycles = 0;
        // SAFETY: an open process handle; every pointer is a local.
        unsafe {
            assert!(QueryProcessCycleTime(process, &mut cycles) != 0);
            assert!(GetProcessTimes(process, &mut a, &mut b, &mut kernel, &mut user) != 0);
        }
        let ns =
            |t: FILETIME| (u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime)) * 100;
        Self {
            cycles,
            kernel: ns(kernel),
            user: ns(user),
        }
    }

    pub fn own() -> Self {
        // SAFETY: a pseudo handle, always valid.
        Self::of(unsafe { GetCurrentProcess() })
    }

    pub fn since(self, before: Self) -> Self {
        Self {
            cycles: self.cycles - before.cycles,
            kernel: self.kernel - before.kernel,
            user: self.user - before.user,
        }
    }
}

/// Pins this process, and the processes it starts from now on, to `mask`.
pub fn pin(mask: usize) {
    // SAFETY: our own process.
    let ok = unsafe { SetProcessAffinityMask(GetCurrentProcess(), mask) };
    assert!(ok != 0, "cannot pin to {mask:#x}");
}

/// Has the close of `stream` reset the connection, so that its port does not
/// wait two minutes in TIME_WAIT.
pub fn close_hard(stream: &TcpStream) {
    let linger = LINGER {
        l_onoff: 1,
        l_linger: 0,
    };
    // SAFETY: an open socket; the option is a local of the size given.
    unsafe {
        setsockopt(
            stream.as_raw_socket() as _,
            SOL_SOCKET,
            SO_LINGER,
            (&linger as *const LINGER).cast(),
            std::mem::size_of::<LINGER>() as i32,
        )
    };
}

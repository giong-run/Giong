#!/usr/bin/env python3
"""Adds the experiment's counters to a source tree of the runtime (measurement
only, never merged): the base (04b61167) or the tree with the fix.

    python3 bench/results/starved-receives/counters.py <copy of the source tree>

A server built from the patched tree appends one line a second to the file
named by `GIONG_STARVED_STATS`: the wall clock, then the cumulative counters in
the order of `COUNTERS` in run.py (parks, enters, SQEs, CQEs, receives of one
buffer armed, other receives armed, ENOBUFS, whole buffers handed out, pieces
of the packed ring, calls of `evacuate`, its scans, waits for the pool, enters
because the submission queue was full, idle polls, receives that waited in the
driver, receives submitted from there). Every anchor must match exactly once;
the script stops at the first that does not.
"""
import sys

root = sys.argv[1]
p=root+'/src/driver/uring.rs'
s=open(p).read()
anchor='''/// `user_data` of operations whose completion nobody waits for, such as cancels.'''
assert anchor in s
s=s.replace(anchor,'''/// EXPERIMENT ONLY (bench/results/starved-receives/counters.py): counters
/// of the starved-receive path, written once a second to the file named by
/// `GIONG_STARVED_STATS` as cumulative values.
pub(crate) mod xstats {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    pub(crate) static C: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
    static LAST: AtomicU64 = AtomicU64::new(0);
    static ON: AtomicU64 = AtomicU64::new(2);
    #[inline]
    pub(crate) fn add(i: usize) {
        C[i].fetch_add(1, Relaxed);
    }
    pub(crate) fn tick() {
        let on = ON.load(Relaxed);
        if on == 0 {
            return;
        }
        if on == 2 {
            ON.store(u64::from(std::env::var_os("GIONG_STARVED_STATS").is_some()), Relaxed);
            return;
        }
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: a valid timespec.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_COARSE, &mut ts) };
        let now = ts.tv_sec as u64;
        if LAST.swap(now, Relaxed) == now {
            return;
        }
        let Some(path) = std::env::var_os("GIONG_STARVED_STATS") else { return };
        let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) else {
            return;
        };
        let mut wall = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: a valid timespec.
        unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut wall) };
        let mut line = format!("{}.{:03}", wall.tv_sec, wall.tv_nsec / 1_000_000);
        for c in &C {
            line.push_str(&format!(" {}", c.load(Relaxed)));
        }
        let _ = writeln!(f, "{line}");
    }
}

'''+anchor,1)

def rep(old,new):
    global s
    assert s.count(old)==1, (s.count(old), old)
    s=s.replace(old,new,1)

rep('''            // Submission queue full: hand what we have to the kernel.
            match self.enter(0, None) {''','''            // Submission queue full: hand what we have to the kernel.
            xstats::add(12);
            match self.enter(0, None) {''')
rep('''        self.inflight += 1;
    }

''','''        self.inflight += 1;
        xstats::add(2);
    }

''') if s.count('''        self.inflight += 1;
    }

''')==1 else None
rep('''        self.poll_deferred = 0;
        let to_submit = self.ring.sq_len() as u32;''','''        self.poll_deferred = 0;
        xstats::add(1);
        let to_submit = self.ring.sq_len() as u32;''')
rep('''    pub(crate) fn park(&mut self, mode: Park) -> Vec<Box<dyn Any>> {
''','''    pub(crate) fn park(&mut self, mode: Park) -> Vec<Box<dyn Any>> {
        xstats::add(0);
        xstats::tick();
''')
rep('''        self.turn = self.turn.wrapping_add(1);
        true
    }''','''        self.turn = self.turn.wrapping_add(1);
        xstats::add(13);
        true
    }''')
rep('''    fn dispatch(&mut self, user_data: u64, res: i32, flags: u32) {''','''    fn dispatch(&mut self, user_data: u64, res: i32, flags: u32) {
        xstats::add(3);''')
rep('''                        self.pool.ran_dry(m.ring);
                        self.starved = true;''','''                        self.pool.ran_dry(m.ring);
                        self.starved = true;
                        xstats::add(6);''')
rep('''                            Received::Data { bid, off, len } => Queued::Piece {
                                bid,
                                off,
                                len,
                                turn: self.turn as u32,
                            },''','''                            Received::Data { bid, off, len } => {
                                xstats::add(if m.ring == RingId::Whole { 7 } else { 8 });
                                Queued::Piece {
                                    bid,
                                    off,
                                    len,
                                    turn: self.turn as u32,
                                }
                            }''')
rep('''        let multishot = matches!(io, MultiIo::Recv { once: false, .. });
''','''        let multishot = matches!(io, MultiIo::Recv { once: false, .. });
        if matches!(io, MultiIo::Recv { .. }) {
            xstats::add(if multishot { 5 } else { 4 });
        }
''')
rep('''        if self.pooled_queued == 0 || self.evacuated == self.turn {
            return;
        }
        self.evacuated = self.turn;''','''        xstats::add(9);
        if self.pooled_queued == 0 || self.evacuated == self.turn {
            return;
        }
        self.evacuated = self.turn;
        xstats::add(10);''')
if 'fn defer_recv' in s:
    rep("""                m.armed_turn = self.starved_recvs.push(key, fd);""", """                xstats::add(14);
                m.armed_turn = self.starved_recvs.push(key, fd);""")
    rep("""            self.push(Sqe::recv_select(next.fd, RingId::Whole.group()).user_data(key as u64));
""", """            xstats::add(15);
            self.push(Sqe::recv_select(next.fd, RingId::Whole.group()).user_data(key as u64));
""")
open(p,'w').write(s)

p=root+'/src/net.rs'
s=open(p).read()
old='''        driver.pool().wait(cx.waker());
        return false;'''
assert s.count(old)==1
s=s.replace(old,'''        #[cfg(target_os = "linux")]
        crate::driver::xstat(11);
        driver.pool().wait(cx.waker());
        return false;''')
open(p,'w').write(s)
p=root+'/src/driver/mod.rs'
s=open(p).read()
old='mod uring;'
assert s.count(old)==1
s=s.replace(old,'''mod uring;
#[cfg(target_os = "linux")]
pub(crate) fn xstat(i: usize) {
    uring::xstats::add(i);
}''')
open(p,'w').write(s)

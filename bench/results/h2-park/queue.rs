//! What it costs to queue a connection by its idle deadline when the
//! deadline is before that of others: put in its place in a sorted
//! `VecDeque`, or pushed on a heap. Entries of earlier parks stay until they
//! are half of the queue, as in `giong-http/src/park.rs`.
//!
//! rustc -O queue.rs && ./queue

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::hint::black_box;
use std::time::Instant;

/// Deadline, connection, generation.
type Entry = (u32, u32, u32);

fn main() {
    println!("parked,sorted_deque_ns,heap_ns");
    for parked in [10_000usize, 100_000, 1_000_000] {
        let deadline = |i: usize| i as u32 * 3;
        let first = || (0..parked).map(|i| (deadline(i), i as u32, 0));
        let mut x = 88172645463325252u64;
        let mut any = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % parked as u64) as usize
        };
        let full = 2 * parked + 64;

        let mut deque: VecDeque<Entry> = first().collect();
        let mut generation = vec![0u32; parked];
        let parks = if parked > 500_000 { 5_000 } else { 30_000 };
        let start = Instant::now();
        for _ in 0..parks {
            let i = any();
            generation[i] += 1;
            if deque.len() >= full {
                deque.retain(|e| generation[e.1 as usize] == e.2);
            }
            let entry = (deadline(i), i as u32, generation[i]);
            let at = deque.partition_point(|e| e.0 <= entry.0);
            deque.insert(at, entry);
        }
        let sorted = start.elapsed().as_nanos() / parks;

        let mut heap: BinaryHeap<Reverse<Entry>> = first().map(Reverse).collect();
        let mut generation = vec![0u32; parked];
        let parks = 3 * parked;
        let start = Instant::now();
        for _ in 0..parks {
            let i = any();
            generation[i] += 1;
            if heap.len() >= full {
                heap.retain(|e| generation[e.0 .1 as usize] == e.0 .2);
            }
            heap.push(Reverse((deadline(i), i as u32, generation[i])));
        }
        let on_heap = start.elapsed().as_nanos() / parks as u128;
        black_box((&deque, &heap));
        println!("{parked},{sorted},{on_heap}");
    }
}

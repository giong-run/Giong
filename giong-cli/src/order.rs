//! Stable sorts that share one compiled sort.
//!
//! `slice::sort_by` is compiled again for every element type and every
//! comparison (driftsort: about 5 KB of machine code each), and the command
//! sorts some twenty kinds of lists, none of them long or on a hot path. These
//! sort a list of positions with one comparison through `&mut dyn FnMut`, so
//! the sort itself is compiled once, then move the elements into that order.
//! The result is the one `slice::sort_by` gives: the sort is stable, so equal
//! elements keep their order.

use std::cmp::Ordering;

/// Like `v.sort()`.
pub fn sort<T: Ord>(v: &mut [T]) {
    sort_by(v, T::cmp);
}

/// Like `v.sort_by_key(key)`.
pub fn sort_by_key<T, K: Ord>(v: &mut [T], mut key: impl FnMut(&T) -> K) {
    sort_by(v, |a, b| key(a).cmp(&key(b)));
}

/// Like `v.sort_by(cmp)`.
pub fn sort_by<T>(v: &mut [T], mut cmp: impl FnMut(&T, &T) -> Ordering) {
    if v.len() < 2 {
        return;
    }
    let mut order: Vec<usize> = (0..v.len()).collect();
    positions(&mut order, &mut |a, b| cmp(&v[a], &v[b]));
    permute(v, &mut order);
}

/// The one instantiation of the standard library's stable sort.
#[inline(never)]
fn positions(order: &mut [usize], cmp: &mut dyn FnMut(usize, usize) -> Ordering) {
    order.sort_by(|&a, &b| cmp(a, b));
}

/// Puts `v[order[i]]` at `i` for every `i`, following each cycle of the
/// permutation with swaps; `order` is left as the identity.
fn permute<T>(v: &mut [T], order: &mut [usize]) {
    for i in 0..v.len() {
        let mut at = i;
        while order[at] != i {
            let from = order[at];
            v.swap(at, from);
            order[at] = at;
            at = from;
        }
        order[at] = at;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny deterministic generator, so the test needs no crate.
    fn numbers(seed: u64, n: usize, modulo: u64) -> Vec<u64> {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x % modulo
            })
            .collect()
    }

    #[test]
    #[allow(clippy::unnecessary_sort_by)] // `sort_by` is what is compared
    fn same_order_as_the_standard_library() {
        for (seed, n, modulo) in [
            (1, 0, 1),
            (2, 1, 5),
            (3, 2, 2),
            (4, 17, 3),
            (5, 100, 10),
            (6, 1000, 1000),
            (7, 5000, 7),
        ] {
            let keys = numbers(seed, n, modulo);
            // (key, original position): equal keys show whether the sort is stable.
            let items: Vec<(u64, usize)> = keys.iter().copied().zip(0..).collect();
            let mut want = items.clone();
            want.sort_by_key(|p| p.0);
            let mut got = items.clone();
            sort_by_key(&mut got, |p| p.0);
            assert_eq!(got, want, "seed {seed}");
            let mut want = items.clone();
            want.sort_by(|a, b| b.0.cmp(&a.0));
            let mut got = items.clone();
            sort_by(&mut got, |a, b| b.0.cmp(&a.0));
            assert_eq!(got, want, "seed {seed}, reversed");
            let mut want: Vec<String> = keys.iter().map(|k| format!("k{k}")).collect();
            let mut got = want.clone();
            want.sort();
            sort(&mut got);
            assert_eq!(got, want, "seed {seed}, strings");
        }
    }
}

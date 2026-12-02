//! Secrets wiped from memory when they are no longer needed: passwords and
//! what is derived from them. The writes are volatile and followed by a
//! compiler fence, so the compiler cannot drop them as dead stores to memory
//! about to be freed.
//!
//! giong-postgres, giong-mysql and giong-redis each keep an identical copy
//! of this file (`src/secret.rs`); a change to one goes to all three.

use std::ops::{Deref, DerefMut};
use std::ptr;
use std::sync::atomic::{compiler_fence, Ordering};

/// Overwrites the bytes `[start, start + len)` with zeros.
///
/// # Safety
///
/// The range must be valid for writes; it may be uninitialised.
unsafe fn wipe_bytes(start: *mut u8, len: usize) {
    for i in 0..len {
        // SAFETY: inside the range the caller vouches for.
        unsafe { ptr::write_volatile(start.add(i), 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// A value whose bytes can be wiped.
pub(crate) trait Wipe {
    /// Overwrites the secret with zeros. A `Vec` or `String` also wipes its
    /// spare capacity, where earlier contents may remain, and is left empty.
    fn wipe(&mut self);
}

/// An integer: any bytes, zeros included, are a valid value.
pub(crate) trait Plain: Copy {}

impl Plain for u8 {}
impl Plain for u32 {}
impl Plain for u64 {}

impl<T: Plain> Wipe for [T] {
    fn wipe(&mut self) {
        // SAFETY: the slice is valid for writes, and zeros are a `T`.
        unsafe { wipe_bytes(self.as_mut_ptr().cast(), std::mem::size_of_val(self)) };
    }
}

impl<T: Plain, const N: usize> Wipe for [T; N] {
    fn wipe(&mut self) {
        self.as_mut_slice().wipe();
    }
}

impl<T: Plain> Wipe for Vec<T> {
    fn wipe(&mut self) {
        let bytes = self.capacity() * std::mem::size_of::<T>();
        // SAFETY: the whole allocation, initialised or not, is valid for
        // writes, and zeros are a `T`.
        unsafe { wipe_bytes(self.as_mut_ptr().cast(), bytes) };
        self.clear();
    }
}

impl Wipe for String {
    fn wipe(&mut self) {
        // SAFETY: the vector is left empty, which is valid UTF-8.
        unsafe { self.as_mut_vec() }.wipe();
    }
}

/// A secret wiped when dropped.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Wiped<T: Wipe>(T);

impl<T: Wipe> Wiped<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(value)
    }
}

impl<T: Wipe> Deref for Wiped<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Wipe> DerefMut for Wiped<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: Wipe> Drop for Wiped<T> {
    fn drop(&mut self) {
        self.0.wipe();
    }
}

/// Never shows the secret.
impl<T: Wipe> std::fmt::Debug for Wiped<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Wiped(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vectors_are_wiped_to_their_capacity_and_left_empty() {
        let mut v = Vec::with_capacity(16);
        v.extend_from_slice(b"hunter2hunter2");
        v.truncate(7);
        let (ptr, cap) = (v.as_ptr(), v.capacity());
        v.wipe();
        assert!(v.is_empty());
        assert_eq!(v.capacity(), cap);
        // SAFETY: the allocation is still `v`'s, and every byte was written.
        let all = unsafe { std::slice::from_raw_parts(ptr, cap) };
        assert!(all.iter().all(|&b| b == 0));
    }

    #[test]
    fn strings_arrays_and_wrappers_are_wiped() {
        let mut s = String::from("secret");
        s.wipe();
        assert!(s.is_empty());
        let mut a = [7u8; 32];
        a.wipe();
        assert_eq!(a, [0; 32]);
        let mut limbs = vec![u32::MAX; 4];
        let ptr = limbs.as_ptr();
        limbs.wipe();
        // SAFETY: the allocation is still `limbs`', and every byte was
        // written.
        assert_eq!(unsafe { std::slice::from_raw_parts(ptr, 4) }, [0; 4]);
        let mut w = Wiped::new(vec![1u8, 2, 3]);
        w.push(4);
        assert_eq!(&w[..], [1, 2, 3, 4]);
        assert_eq!(format!("{w:?}"), "Wiped(..)");
    }

    /// The three crates keep identical copies of this file.
    #[test]
    fn the_copies_in_the_three_database_crates_are_the_same() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let copies: Vec<String> = ["giong-postgres", "giong-mysql", "giong-redis"]
            .iter()
            .filter_map(|c| std::fs::read_to_string(root.join(c).join("src/secret.rs")).ok())
            .collect();
        if copies.len() < 3 {
            return; // a published crate, or a test binary run without the source tree
        }
        assert!(
            copies.iter().all(|c| *c == copies[0]),
            "src/secret.rs differs between giong-postgres, giong-mysql and giong-redis"
        );
    }
}

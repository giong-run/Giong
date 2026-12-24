//! Records of what is at rest, packed next to each other.
//!
//! What an idle connection keeps is some hundred bytes. On the heap, each such
//! block would lie between what the connections freed as they went idle, ten
//! times as much: the allocator gives memory back in whole pages, so two
//! hundred bytes left in every page kept all of it. Here the records of many
//! connections share a chunk, and a chunk goes as soon as its last record
//! does: bytes on [`Shelves`], values of one type on a [`Rack`].
//!
//! For the crates of this workspace (idle HTTP/2 connections of giong-http,
//! silent connections of giong-quic), not part of the API.

use std::collections::BTreeSet;

/// The most records in a chunk: a bit each.
const PER_CHUNK: usize = 32;
/// About how large a chunk of small records is.
const CHUNK: usize = 8 * 1024;
/// The smallest record's room.
const SMALLEST: usize = 64;

/// Records by size: those of up to an eighth more than another share its
/// chunks.
#[derive(Default)]
pub struct Shelves(Vec<Shelf>);

/// Where a record is.
#[derive(Debug)]
pub struct Place {
    /// The chunk of its shelf, times [`PER_CHUNK`], and its place in it.
    at: u32,
    shelf: u16,
    len: u16,
}

/// The records of one size.
#[derive(Default)]
struct Shelf {
    chunks: Vec<Chunk>,
    /// The chunks that are not full. The first of them takes the next
    /// record, so that the last ones empty.
    room: BTreeSet<u32>,
}

#[derive(Default)]
struct Chunk {
    /// Empty while no place is used.
    bytes: Box<[u8]>,
    /// A bit per place in use.
    used: u32,
}

impl Drop for Chunk {
    fn drop(&mut self) {
        if self.used != 0 {
            wipe(&mut self.bytes);
        }
    }
}

/// Overwrites `bytes`, which nothing reads again.
fn wipe(bytes: &mut [u8]) {
    bytes.fill(0);
    std::hint::black_box(bytes);
}

/// The shelf for records of `len` bytes, and the room each has there.
fn shelf_of(len: usize) -> (usize, usize) {
    let len = len.max(SMALLEST);
    // Eight sizes from each power of two to the next.
    let power = len.ilog2();
    let step = 1usize << (power - 3);
    let eighths = (len - (1 << power)).div_ceil(step);
    let shelf = (power - SMALLEST.ilog2()) as usize * 8 + eighths;
    (shelf, (1 << power) + eighths * step)
}

/// Records in a chunk of the shelf with `size` bytes for each.
fn per_chunk(size: usize) -> usize {
    (CHUNK / size).clamp(1, PER_CHUNK)
}

impl Shelves {
    /// Keeps `record`, of less than 64 KiB.
    pub fn put(&mut self, record: &[u8]) -> Place {
        let len = u16::try_from(record.len()).expect("a record below 64 KiB");
        let (index, size) = shelf_of(record.len());
        if self.0.len() <= index {
            self.0.resize_with(index + 1, Shelf::default);
        }
        let shelf = &mut self.0[index];
        let n = per_chunk(size);
        let at = match shelf.room.first() {
            Some(&at) => at,
            None => {
                let at = u32::try_from(shelf.chunks.len()).expect("fewer than 2^32 chunks");
                shelf.chunks.push(Chunk::default());
                shelf.room.insert(at);
                at
            }
        };
        let chunk = &mut shelf.chunks[at as usize];
        if chunk.bytes.is_empty() {
            chunk.bytes = vec![0; n * size].into_boxed_slice();
        }
        let place = chunk.used.trailing_ones() as usize;
        chunk.used |= 1 << place;
        if chunk.used.count_ones() as usize == n {
            shelf.room.remove(&at);
        }
        chunk.bytes[place * size..][..record.len()].copy_from_slice(record);
        Place {
            at: at * PER_CHUNK as u32 + place as u32,
            shelf: index as u16,
            len,
        }
    }

    /// Takes the record at `place` out, onto the end of `into`. No copy of it
    /// stays here: it may hold secrets.
    pub fn take(&mut self, place: Place, into: &mut Vec<u8>) {
        let len = usize::from(place.len);
        let (_, size) = shelf_of(len);
        let shelf = &mut self.0[usize::from(place.shelf)];
        let (at, place) = (place.at / PER_CHUNK as u32, place.at as usize % PER_CHUNK);
        let chunk = &mut shelf.chunks[at as usize];
        let record = &mut chunk.bytes[place * size..][..len];
        into.extend_from_slice(record);
        wipe(record);
        chunk.used &= !(1 << place);
        shelf.room.insert(at);
        if chunk.used == 0 {
            chunk.bytes = Box::default();
            while shelf.chunks.last().is_some_and(|last| last.used == 0) {
                shelf.chunks.pop();
                shelf.room.remove(&(shelf.chunks.len() as u32));
            }
        }
    }
}

/// Values of one type, `PER_CHUNK` to a chunk. They never move while they
/// are here, so that no copy of one stays behind.
#[derive(Debug)]
pub struct Rack<T> {
    chunks: Vec<Option<Box<Bay<T>>>>,
    /// The chunks that are not full; the first takes the next value.
    room: BTreeSet<u32>,
}

type Bay<T> = [Option<T>; PER_CHUNK];

/// Where a value is on its [`Rack`].
#[derive(Debug)]
pub struct Spot(u32);

impl Spot {
    fn at(&self) -> (usize, usize) {
        let at = self.0 as usize;
        (at / PER_CHUNK, at % PER_CHUNK)
    }
}

impl<T> Default for Rack<T> {
    fn default() -> Self {
        Rack {
            chunks: Vec::new(),
            room: BTreeSet::new(),
        }
    }
}

impl<T> Rack<T> {
    pub fn put(&mut self, value: T) -> Spot {
        let at = match self.room.first() {
            Some(&at) => at,
            None => {
                let at = u32::try_from(self.chunks.len()).expect("fewer than 2^32 chunks");
                self.chunks.push(None);
                self.room.insert(at);
                at
            }
        };
        let empty = || Box::new([const { None }; PER_CHUNK]);
        let bay = self.chunks[at as usize].get_or_insert_with(empty);
        let mut free = (0..PER_CHUNK).filter(|&i| bay[i].is_none());
        let place = free.next().expect("a chunk with room");
        if free.next().is_none() {
            self.room.remove(&at);
        }
        bay[place] = Some(value);
        Spot(at * PER_CHUNK as u32 + place as u32)
    }

    pub fn get(&self, spot: &Spot) -> &T {
        let (at, place) = spot.at();
        let bay = self.chunks[at].as_ref().expect("a chunk in use");
        bay[place].as_ref().expect("a value put here")
    }

    pub fn take(&mut self, spot: Spot) -> T {
        let (at, place) = spot.at();
        let bay = self.chunks[at].as_mut().expect("a chunk in use");
        let value = bay[place].take().expect("a value put here");
        self.room.insert(at as u32);
        if bay.iter().all(Option::is_none) {
            self.chunks[at] = None;
            while self.chunks.last().is_some_and(Option::is_none) {
                self.chunks.pop();
                self.room.remove(&(self.chunks.len() as u32));
            }
        }
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shelf_has_room_for_its_records_and_little_more() {
        let mut before = (0, 0);
        for len in 0..=usize::from(u16::MAX) {
            let (shelf, size) = shelf_of(len);
            assert!(size >= len, "{len} bytes in {size}");
            assert!(
                size <= SMALLEST || size * 8 <= len * 9 + 8,
                "{len} in {size}"
            );
            // A shelf has one size, and a larger record a later shelf.
            assert!(
                (shelf, size) == before || (shelf >= before.0 && size > before.1),
                "{len}: {before:?} then {:?}",
                (shelf, size)
            );
            before = (shelf, size);
        }
    }

    /// One in the middle is not taken off the shelf, but keeps no memory.
    #[test]
    fn an_empty_chunk_among_others_has_no_bytes() {
        let mut shelves = Shelves::default();
        let record = [7; 100];
        let (shelf, size) = shelf_of(record.len());
        let n = per_chunk(size);
        let mut places: Vec<Place> = (0..3 * n).map(|_| shelves.put(&record)).collect();
        for place in places.drain(n..2 * n) {
            shelves.take(place, &mut Vec::new());
        }
        let held = |shelves: &Shelves| -> Vec<usize> {
            let chunks = shelves.0[shelf].chunks.iter();
            chunks.map(|chunk| chunk.bytes.len()).collect()
        };
        assert_eq!(held(&shelves), [n * size, 0, n * size]);
        places.push(shelves.put(&record));
        assert_eq!(held(&shelves), [n * size; 3]);
    }

    #[test]
    fn records_come_back_as_they_were_and_empty_chunks_go() {
        let mut shelves = Shelves::default();
        let mut kept: Vec<(Place, Vec<u8>)> = Vec::new();
        let mut rng = 1u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng as usize
        };
        for round in 0..20_000usize {
            // Grows for a while, then shrinks, again and again.
            let grow = if round / 2_000 % 2 == 0 { 3 } else { 1 };
            if next() % 4 < grow {
                let record = vec![round as u8; next() % 700];
                kept.push((shelves.put(&record), record));
            } else if !kept.is_empty() {
                let (place, record) = kept.swap_remove(next() % kept.len());
                let mut out = vec![7];
                shelves.take(place, &mut out);
                assert_eq!(out[0], 7);
                assert_eq!(out[1..], record);
            }
        }
        for (place, record) in kept {
            let mut out = Vec::new();
            shelves.take(place, &mut out);
            assert_eq!(out, record);
        }
        for shelf in &shelves.0 {
            assert!(shelf.chunks.is_empty() && shelf.room.is_empty());
        }
    }

    #[test]
    fn a_record_taken_out_leaves_nothing_behind() {
        let mut shelves = Shelves::default();
        let kept = shelves.put(&[1; 100]);
        let place = shelves.put(&[0xaa; 100]);
        let mut out = Vec::new();
        shelves.take(place, &mut out);
        assert_eq!(out, [0xaa; 100]);
        let holds = |s: &Shelves, b: u8| {
            let mut chunks = s.0.iter().flat_map(|shelf| &shelf.chunks);
            chunks.any(|chunk| chunk.bytes.contains(&b))
        };
        assert!(holds(&shelves, 1) && !holds(&shelves, 0xaa));
        shelves.take(kept, &mut out);
        assert!(!holds(&shelves, 1));
    }

    #[test]
    fn values_stay_where_they_are_put_and_empty_chunks_go() {
        let mut rack = Rack::default();
        let mut kept: Vec<(Spot, Box<usize>, *const Box<usize>)> = Vec::new();
        let mut rng = 1usize;
        for round in 0..20_000usize {
            rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let grow = if round / 2_000 % 2 == 0 { 3 } else { 1 };
            if (rng >> 33) % 4 < grow {
                let spot = rack.put(Box::new(round));
                let at: *const _ = rack.get(&spot);
                kept.push((spot, Box::new(round), at));
            } else if !kept.is_empty() {
                let (spot, value, at) = kept.swap_remove((rng >> 35) % kept.len());
                assert_eq!(rack.get(&spot) as *const _, at);
                assert_eq!(rack.take(spot), value);
            }
            let chunks = rack.chunks.iter().flatten().count();
            assert!(chunks <= kept.len());
        }
        for (spot, value, at) in kept {
            assert_eq!(rack.get(&spot) as *const _, at);
            assert_eq!(rack.take(spot), value);
        }
        assert!(rack.chunks.is_empty() && rack.room.is_empty());
    }
}

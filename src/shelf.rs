//! Records of what is at rest, packed next to each other.
//!
//! What an idle connection keeps is some hundred bytes. On the heap, each such
//! block would lie between what the connections freed as they went idle, ten
//! times as much: the allocator gives memory back in whole pages, so two
//! hundred bytes left in every page kept all of it. Here the records of many
//! connections share a chunk, and a chunk goes as soon as its last record
//! does: bytes on [`Shelves`], values of one type on a [`Rack`].
//!
//! What comes back from here needs its blocks again: [`Spares`] keeps some of
//! those that went empty, so that they need not come from the allocator, where
//! they lie cold among what else was freed.
//!
//! For the crates of this workspace (idle HTTP/2 connections of giong-http,
//! silent connections of giong-quic), not part of the API.

use std::collections::BTreeSet;
use std::mem::MaybeUninit;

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

/// Bytes to put on [`Shelves`]: no more of them than a [`Place`] can say. No
/// `Debug`, as they may be secrets.
pub struct Record<B>(B);

impl Record<()> {
    /// The most bytes in a record.
    pub const MOST: usize = u16::MAX as usize;
}

impl<B: AsRef<[u8]>> Record<B> {
    /// `bytes` as a record; `None` if there are more than [`Record::MOST`].
    pub fn new(bytes: B) -> Option<Record<B>> {
        (bytes.as_ref().len() <= Record::MOST).then_some(Record(bytes))
    }

    pub fn into_inner(self) -> B {
        self.0
    }
}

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

/// Takes the value out of `place` and overwrites what it was in: a value
/// moved out leaves its bytes behind, and it may hold secrets.
pub fn take_out<T>(place: &mut Option<T>) -> Option<T> {
    let value = place.take();
    let place: *mut Option<T> = place;
    // SAFETY: `place` comes from a `&mut`, so it is aligned and valid for
    // writes, and nothing else reaches it. It holds `None`, which owns
    // nothing, so nothing is lost by writing over it. Zeros need not be an
    // `Option<T>`: nobody reads one there (`black_box` has only the address)
    // before the `None` is written, and nothing in between can panic.
    unsafe {
        place.write_bytes(0, 1);
        std::hint::black_box(place).write(None);
    }
    value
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
    /// Keeps a copy of `record`.
    pub fn put<B: AsRef<[u8]>>(&mut self, record: &Record<B>) -> Place {
        let record = record.0.as_ref();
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
            len: record.len() as u16,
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

    pub fn get_mut(&mut self, spot: &Spot) -> &mut T {
        let (at, place) = spot.at();
        let bay = self.chunks[at].as_mut().expect("a chunk in use");
        bay[place].as_mut().expect("a value put here")
    }

    /// Takes the value at `spot` out. No copy of it stays here.
    pub fn take(&mut self, spot: Spot) -> T {
        let (at, place) = spot.at();
        let bay = self.chunks[at].as_mut().expect("a chunk in use");
        let value = take_out(&mut bay[place]).expect("a value put here");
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

/// Blocks for values of one type, kept empty: what they held is dropped and
/// overwritten. As many as were asked for lately ([`Spares::settle`]), so
/// none where nothing comes back.
pub struct Spares<T> {
    blocks: Vec<Box<MaybeUninit<T>>>,
    /// The most to keep.
    room: usize,
    /// Those asked for since the last [`Spares::settle`].
    asked: usize,
}

impl<T> Default for Spares<T> {
    fn default() -> Self {
        Spares {
            blocks: Vec::new(),
            room: 0,
            asked: 0,
        }
    }
}

impl<T> Spares<T> {
    /// `value` in a block of its own, one kept here if there is one.
    pub fn boxed(&mut self, value: T) -> Box<T> {
        self.asked += 1;
        let Some(mut block) = self.blocks.pop() else {
            return Box::new(value);
        };
        block.write(value);
        // SAFETY: the block came from a `Box<T>` or has the same layout, and
        // was just filled with a `T`.
        unsafe { Box::from_raw(Box::into_raw(block).cast::<T>()) }
    }

    /// Drops what is in `block`, and keeps the block if there is room for it.
    /// Returns whether it did.
    pub fn keep(&mut self, block: Box<T>) -> bool {
        if self.blocks.len() >= self.room {
            return false;
        }
        let block = Box::into_raw(block);
        // SAFETY: `block` is a whole box, given up by `into_raw`: its value is
        // dropped once, here, and not read again. It may have held secrets,
        // and may lie here for long, so all of it is overwritten, what lies
        // between the fields too. A `MaybeUninit<T>` has the layout of a `T`
        // and may hold anything, so the box can be one of those from now on.
        // Should the drop panic, the block leaks.
        let block = unsafe {
            block.drop_in_place();
            block.write_bytes(0, 1);
            Box::from_raw(std::hint::black_box(block).cast::<MaybeUninit<T>>())
        };
        self.blocks.push(block);
        true
    }

    /// From now on keeps as many as were asked for since the last call.
    /// Returns how many went.
    pub fn settle(&mut self) -> usize {
        self.room = std::mem::take(&mut self.asked);
        let gone = self.blocks.len().saturating_sub(self.room);
        self.blocks.truncate(self.room);
        self.blocks.shrink_to(self.room);
        gone
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Shelves {
        fn keep(&mut self, bytes: &[u8]) -> Place {
            self.put(&Record::new(bytes).expect("a short one"))
        }
    }

    /// What does not fit is no record, before there is anything to undo.
    #[test]
    fn a_record_is_as_long_as_its_place_can_say() {
        let (mut shelves, mut out) = (Shelves::default(), Vec::new());
        let bytes = vec![7; Record::MOST + 1];
        assert!(Record::new(&bytes[..]).is_none());
        let place = shelves.keep(&bytes[1..]);
        shelves.take(place, &mut out);
        assert_eq!(out, bytes[1..]);
    }

    #[test]
    fn a_shelf_has_room_for_its_records_and_little_more() {
        let mut before = (0, 0);
        for len in 0..=Record::MOST {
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
        let mut places: Vec<Place> = (0..3 * n).map(|_| shelves.keep(&record)).collect();
        for place in places.drain(n..2 * n) {
            shelves.take(place, &mut Vec::new());
        }
        let held = |shelves: &Shelves| -> Vec<usize> {
            let chunks = shelves.0[shelf].chunks.iter();
            chunks.map(|chunk| chunk.bytes.len()).collect()
        };
        assert_eq!(held(&shelves), [n * size, 0, n * size]);
        places.push(shelves.keep(&record));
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
                kept.push((shelves.keep(&record), record));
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
        let kept = shelves.keep(&[1; 100]);
        let place = shelves.keep(&[0xaa; 100]);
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

    /// What was taken out is not where it was, whatever the type says of
    /// which bytes may be anything.
    #[test]
    #[cfg_attr(miri, ignore = "looks at bytes that nothing is said of")]
    fn a_value_taken_out_leaves_nothing_behind() {
        /// Whether a value of 100 times `byte` is in `place`, or a part of
        /// one: eight in a row, as one or two may be there by chance.
        fn holds<T>(place: &T, byte: u8) -> bool {
            let at = std::ptr::from_ref(place).cast::<u8>();
            // SAFETY: within `place`. Bytes that were never written may be
            // anything, which is all that is asked of them.
            let bytes = (0..size_of::<T>()).map(|i| unsafe { at.add(i).read_volatile() });
            bytes.collect::<Vec<_>>().windows(8).any(|w| w == [byte; 8])
        }
        let mut rack = Rack::default();
        let kept = rack.put([0xbb_u8; 100]);
        let spot = rack.put([0xaa; 100]);
        let bay = |rack: &Rack<[u8; 100]>, byte| holds(&**rack.chunks[0].as_ref().unwrap(), byte);
        assert_eq!((bay(&rack, 0xaa), bay(&rack, 0xbb)), (true, true));
        assert_eq!(rack.take(spot), [0xaa; 100]);
        assert_eq!((bay(&rack, 0xaa), bay(&rack, 0xbb)), (false, true));
        assert_eq!(rack.take(kept), [0xbb; 100]);

        // With and without a byte of its own to say that there is none.
        let mut place = Some((Box::new(7), [0xaa_u8; 100]));
        assert!(holds(&place, 0xaa));
        let (seven, bytes) = take_out(&mut place).unwrap();
        assert_eq!((*seven, bytes), (7, [0xaa; 100]));
        assert!(place.is_none() && !holds(&place, 0xaa));
        assert!(take_out(&mut place).is_none() && place.is_none());
    }

    /// Blocks go round: what was in one is dropped once and gone from it, and
    /// there are never more than were asked for of late.
    #[test]
    fn spare_blocks_are_empty_and_no_more_than_were_asked_for() {
        use std::rc::Rc;
        let held = Rc::new(());
        let value = |n: u64| ([n; 40], held.clone());
        let mut spares = Spares::default();
        assert!(!spares.keep(Box::new(value(1))), "nobody asked for one yet");
        assert_eq!(Rc::strong_count(&held), 1);
        let out: Vec<_> = (0..3).map(|n| spares.boxed(value(n))).collect();
        assert_eq!((spares.settle(), Rc::strong_count(&held)), (0, 4));
        let kept = out.into_iter().map(|b| spares.keep(b));
        assert_eq!(kept.collect::<Vec<_>>(), [true; 3]);
        assert!(!spares.keep(Box::new(value(9))), "three were asked for");
        assert_eq!((spares.len(), Rc::strong_count(&held)), (3, 1));
        for block in &spares.blocks {
            // SAFETY: the block was overwritten whole, with zeros.
            let bytes = unsafe { std::slice::from_raw_parts(block.as_ptr().cast::<u8>(), 320) };
            assert!(bytes.iter().all(|&b| b == 0), "something stayed");
        }
        // Filled again, in the block that was freed last.
        let at = spares.blocks[2].as_ptr() as usize;
        let again = spares.boxed(value(7));
        assert_eq!((&*again as *const _ as usize, again.0), (at, [7; 40]));
        drop(again);
        assert_eq!((spares.settle(), spares.len()), (1, 1));
        assert_eq!((spares.settle(), spares.is_empty()), (1, true));
        assert_eq!(Rc::strong_count(&held), 1);
    }
}

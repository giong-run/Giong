//! The engine over the journal in memory.

mod common;

use common::suite::Place;
use giong_durable::MemoryJournal;

struct Memory(MemoryJournal);

impl Place for Memory {
    type J = MemoryJournal;
    const SHARED: bool = true;
    fn new(_: &str) -> Option<Self> {
        Some(Memory(MemoryJournal::new()))
    }
    async fn journal(&self) -> MemoryJournal {
        self.0.clone()
    }
}

suite!(Memory);

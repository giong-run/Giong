//! The bytes of the file: its header and its records (the format is written
//! down in the documentation of [`file`](super)).

use std::rc::Rc;

use super::hash::Key;
use super::index::{Applied, Msg, Step};
use crate::store::Kind;

pub(super) const MAGIC: &[u8; 8] = b"GIONGJL2";
/// The bytes of the header.
pub(super) const HEADER: usize = 40;
/// The bytes of a record before its kind: the length of kind and body.
pub(super) const LEN: usize = 4;
/// The bytes of a record after its body.
pub(super) const CHECK: usize = 8;
/// The most bytes of kind and body in one record: 1 GiB.
pub(super) const MAX_RECORD: usize = 1 << 30;

pub(super) const ENTRY: u8 = 1;
pub(super) const MESSAGE: u8 = 2;
pub(super) const CONSUMED: u8 = 3;
pub(super) const DELETE: u8 = 4;
pub(super) const META: u8 = 5;
/// Ends a batch; its body is the offset where the batch starts.
pub(super) const COMMIT: u8 = 6;
pub(super) const START: u8 = 7;

/// The bytes of a whole record whose body has `body` bytes.
pub(super) const fn record_size(body: usize) -> u64 {
    (LEN + 1 + body + CHECK) as u64
}

pub(super) const COMMIT_SIZE: u64 = record_size(8);
pub(super) const META_SIZE: u64 = record_size(8);

/// The bytes of a run.
pub(super) const RUN: usize = 16;

/// The bytes of a start before its workflow's key: length, kind, run and
/// the key's length.
const START_FIXED: usize = LEN + 1 + RUN + 4;

/// The bytes of a start before its data.
pub(super) const fn start_head(key: usize) -> usize {
    START_FIXED + key
}

pub(super) const fn start_size(key: usize, data: usize) -> u64 {
    (start_head(key) + data + CHECK) as u64
}

/// The bytes of an entry before its name: length, kind, run, seq, the
/// entry's kind, the name's length and the time.
pub(super) const ENTRY_HEAD: usize = LEN + 1 + RUN + 4 + 1 + 4 + 8;

/// The bytes of a message before its topic: length, kind, number, run,
/// whether it was consumed, and the topic's length.
const MESSAGE_FIXED: usize = LEN + 1 + 8 + RUN + 1 + 4;
/// Where a message says whether it was consumed.
pub(super) const CONSUMED_AT: usize = LEN + 1 + 8 + RUN;

/// As many bytes as say which record this is, for every kind.
pub(super) const HEAD: usize = ENTRY_HEAD;

/// `data` counts the name in, which lies before the value.
pub(super) const fn entry_size(data: usize) -> u64 {
    (ENTRY_HEAD + data + CHECK) as u64
}

/// The bytes of a message before its data.
pub(super) const fn message_head(topic: usize, key: usize) -> usize {
    MESSAGE_FIXED + topic + 4 + key
}

pub(super) const fn message_size(topic: usize, key: usize, data: usize) -> u64 {
    (message_head(topic, key) + data + CHECK) as u64
}

/// A message without a key stores this as its key's length.
const NO_KEY: u32 = u32::MAX;

/// The bytes of an entry before its name. The length of the whole fits:
/// [`MAX_RECORD`] was checked.
pub(super) fn encode_entry_head(
    run: u128,
    seq: u32,
    kind: Kind,
    name: &str,
    at: u64,
) -> [u8; ENTRY_HEAD - LEN - 1] {
    let mut b = [0; ENTRY_HEAD - LEN - 1];
    b[..16].copy_from_slice(&run.to_le_bytes());
    b[16..20].copy_from_slice(&seq.to_le_bytes());
    b[20] = kind as u8;
    b[21..25].copy_from_slice(&(name.len() as u32).to_le_bytes());
    b[25..].copy_from_slice(&at.to_le_bytes());
    b
}

/// The bytes of a start between its kind and its data.
pub(super) fn encode_start_head(run: u128, key: &str) -> Vec<u8> {
    let mut b = Vec::with_capacity(start_head(key.len()));
    b.extend_from_slice(&run.to_le_bytes());
    b.extend_from_slice(&(key.len() as u32).to_le_bytes());
    b.extend_from_slice(key.as_bytes());
    b
}

/// The bytes of a message between its kind and its data.
pub(super) fn encode_message_head(id: u64, run: u128, topic: &str, key: Option<&str>) -> Vec<u8> {
    let mut b = Vec::with_capacity(message_head(topic.len(), key.map_or(0, str::len)));
    b.extend_from_slice(&id.to_le_bytes());
    b.extend_from_slice(&run.to_le_bytes());
    b.push(0);
    b.extend_from_slice(&(topic.len() as u32).to_le_bytes());
    b.extend_from_slice(topic.as_bytes());
    b.extend_from_slice(&key.map_or(NO_KEY, |k| k.len() as u32).to_le_bytes());
    b.extend_from_slice(key.unwrap_or("").as_bytes());
    b
}

/// The header of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Header {
    /// What the file's records are checked with.
    pub(super) key: Key,
    /// How far the log went when the file got its name. All of that was
    /// durable, so damage in it is never a batch that a crash tore.
    pub(super) whole: u64,
}

/// What the start of a file says about it.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Start {
    /// Nothing was ever in it: it is empty, or a crash came while it was
    /// made.
    Fresh,
    Journal(Header),
    /// It starts like a journal, with a header that fails its check.
    Damaged,
    /// Something else.
    Foreign,
}

impl Header {
    pub(super) fn encode(&self) -> [u8; HEADER] {
        let mut b = [0; HEADER];
        b[..8].copy_from_slice(MAGIC);
        b[8..24].copy_from_slice(&self.key.to_bytes());
        b[24..32].copy_from_slice(&self.whole.to_le_bytes());
        let check = self.key.hash(&b[..32]);
        b[32..].copy_from_slice(&check.to_le_bytes());
        b
    }

    /// Reads the first [`HEADER`] bytes of a file, or all it has.
    ///
    /// The header is durable before the first record is written, so a file
    /// that ends inside it, or holds zeros in its place and nothing after
    /// it, never held a record.
    pub(super) fn decode(bytes: &[u8], file_len: u64) -> Start {
        let ends_in_it = file_len < HEADER as u64;
        let zeros = bytes.iter().all(|&b| b == 0) && file_len <= HEADER as u64;
        let magic = &bytes[..bytes.len().min(MAGIC.len())];
        if zeros || ends_in_it && MAGIC.starts_with(magic) {
            return Start::Fresh;
        }
        if magic != MAGIC {
            return Start::Foreign;
        }
        let mut f = Fields(&bytes[MAGIC.len()..]);
        let header = (|| {
            let key = Key::from_bytes(f.take(16)?.try_into().ok()?);
            let whole = f.u64()?;
            (f.u64()? == key.hash(&bytes[..HEADER - CHECK])).then_some(Header { key, whole })
        })();
        header.map_or(Start::Damaged, Start::Journal)
    }
}

/// Reads numbers off the front of some bytes.
pub(super) struct Fields<'a>(pub(super) &'a [u8]);

impl<'a> Fields<'a> {
    pub(super) fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Some(head)
    }
    pub(super) fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    pub(super) fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
    }
    pub(super) fn u64(&mut self) -> Option<u64> {
        self.take(8)
            .map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes")))
    }
    pub(super) fn run(&mut self) -> Option<u128> {
        self.take(RUN)
            .map(|b| u128::from_le_bytes(b.try_into().expect("16 bytes")))
    }
    fn str(&mut self, len: u32) -> Option<&'a str> {
        std::str::from_utf8(self.take(len as usize)?).ok()
    }
}

/// The length of kind and body, and the kind, of the record that starts
/// with `bytes`; `None` if there is none (zeros, the end of the file).
pub(super) fn record_head(bytes: &[u8]) -> Option<(usize, u8)> {
    let mut f = Fields(bytes);
    let len = f.u32()? as usize;
    let kind = f.u8()?;
    (1..=MAX_RECORD).contains(&len).then_some((len, kind))
}

/// The name at the front of the `data` that follows an entry's `head`, if it
/// is the entry `seq` of `run`.
pub(super) fn entry_name<'a>(head: &[u8], data: &'a [u8], run: u128, seq: u32) -> Option<&'a str> {
    let mut f = Fields(head.get(LEN + 1..)?);
    let same = f.run()? == run && f.u32()? == seq;
    let _kind = f.u8()?;
    let len = f.u32().filter(|_| same)?;
    Fields(data).str(len)
}

/// How many bytes of a record [`decode`] needs: all but the data of a start,
/// an entry or a message. `len` is the length of its kind and body, `record` its
/// first [`HEAD`] bytes at least (or all it has). When that is too little to
/// tell, the answer is more than `record` holds: ask again with that much.
/// `None` if it is no record of this format.
pub(super) fn head_size(record: &[u8], len: usize) -> Option<usize> {
    let number = |at: usize| Fields(record.get(at..)?).u32();
    let size = match *record.get(LEN)? {
        START => start_head(number(START_FIXED - 4)? as usize),
        ENTRY => ENTRY_HEAD,
        MESSAGE => {
            let topic = number(MESSAGE_FIXED - 4)? as usize;
            match number(MESSAGE_FIXED + topic) {
                None | Some(NO_KEY) => message_head(topic, 0),
                Some(key) => message_head(topic, key as usize),
            }
        }
        _ => LEN + len,
    };
    (size <= LEN + len).then_some(size)
}

/// What the record at file offset `off` does to the index. `head` holds its
/// first [`head_size`] bytes, `len` the length of its kind and body.
pub(super) fn decode(head: &[u8], len: usize, off: u64) -> Option<Applied> {
    let mut f = Fields(head.get(LEN + 1..)?);
    Some(match head[LEN] {
        START => {
            let run = f.run()?;
            let key_len = f.u32()?;
            let key: Rc<str> = f.str(key_len)?.into();
            let data = LEN + len - start_head(key.len());
            Applied::Start {
                run,
                key,
                step: Step::new(off, 0, Kind::Start, data as u32),
            }
        }
        ENTRY => {
            let run = f.run()?;
            let seq = f.u32()?;
            let kind = match f.u8()? {
                1 => Kind::Step,
                2 => Kind::Finish,
                _ => return None,
            };
            let _name_len = f.u32()?;
            let at = f.u64()?;
            let data = LEN + len - ENTRY_HEAD;
            Applied::Entry {
                run,
                step: Step::new(off, seq, kind, data as u32),
                at,
            }
        }
        MESSAGE => {
            let id = f.u64()?;
            let run = f.run()?;
            let consumed = f.u8()? != 0;
            let topic_len = f.u32()?;
            let topic: Rc<str> = f.str(topic_len)?.into();
            let key: Option<Rc<str>> = match f.u32()? {
                NO_KEY => None,
                n => Some(f.str(n)?.into()),
            };
            let before = message_head(topic.len(), key.as_deref().map_or(0, str::len));
            let m = Msg {
                run,
                off,
                topic,
                key,
                len: (LEN + len - before) as u32,
            };
            Applied::Message(Box::new((id, m, consumed)))
        }
        CONSUMED => Applied::Consumed(f.u64()?),
        DELETE => Applied::Delete(f.run()?),
        _ => return None,
    })
}

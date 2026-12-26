//! Writing records in pieces: a record is encoded, hashed and written a
//! chunk at a time, however long it is, and other tasks run while a chunk is
//! on its way.

use std::io;

use super::disk::{Disk, LogFile};
use super::format::{
    encode_entry_head, encode_message_head, encode_start_head, COMMIT, ENTRY, MESSAGE, START,
};
use super::hash::Hasher;
use super::index::{Msg, Step};
use crate::store::{Kind, Message, Record, Start};

/// Appends records from an offset of a file on.
pub(super) struct Out<'a> {
    disk: &'a Disk,
    log: &'a LogFile,
    /// Where `buf` goes.
    at: u64,
    buf: Vec<u8>,
    chunk: usize,
    /// The check of the record being written, up to `buf[hashed..]`.
    hasher: Hasher,
    hashed: usize,
}

impl<'a> Out<'a> {
    pub(super) fn new(disk: &'a Disk, log: &'a LogFile, at: u64, chunk: usize) -> Self {
        Out {
            disk,
            log,
            at,
            buf: Vec::new(),
            chunk,
            hasher: log.key.hasher(),
            hashed: 0,
        }
    }

    /// Where the next byte goes.
    pub(super) fn pos(&self) -> u64 {
        self.at + self.buf.len() as u64
    }

    /// Starts a record whose kind and body [`put`](Self::put) appends; gives
    /// its offset.
    pub(super) fn begin(&mut self, len: usize) -> u64 {
        self.hasher = self.log.key.hasher();
        self.hashed = self.buf.len();
        let off = self.pos();
        self.buf.extend_from_slice(&(len as u32).to_le_bytes());
        off
    }

    pub(super) async fn put(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        loop {
            let room = self.chunk.saturating_sub(self.buf.len());
            let (now, rest) = bytes.split_at(room.min(bytes.len()));
            self.buf.extend_from_slice(now);
            if rest.is_empty() {
                return Ok(());
            }
            bytes = rest;
            self.hasher.write(&self.buf[self.hashed..]);
            self.flush().await?;
        }
    }

    pub(super) async fn finish(&mut self) -> io::Result<()> {
        self.hasher.write(&self.buf[self.hashed..]);
        let check = self.hasher.clone().finish();
        self.buf.extend_from_slice(&check.to_le_bytes());
        if self.buf.len() >= self.chunk {
            self.flush().await?;
        }
        Ok(())
    }

    /// Writes what is gathered.
    pub(super) async fn flush(&mut self) -> io::Result<()> {
        self.hashed = 0;
        if self.buf.is_empty() {
            return Ok(());
        }
        let buf = std::mem::take(&mut self.buf);
        let (res, mut buf) = self.disk.write(self.log, buf, self.at).await;
        self.at += buf.len() as u64;
        buf.clear();
        self.buf = buf;
        res
    }

    async fn record(&mut self, kind: u8, parts: [&[u8]; 2]) -> io::Result<u64> {
        let off = self.begin(1 + parts[0].len() + parts[1].len());
        self.put(&[kind]).await?;
        for part in parts {
            self.put(part).await?;
        }
        self.finish().await?;
        Ok(off)
    }

    /// A record whose body is short.
    pub(super) async fn short(&mut self, kind: u8, body: &[u8]) -> io::Result<()> {
        self.record(kind, [body, &[]]).await.map(|_| ())
    }

    pub(super) async fn start(&mut self, s: &Start) -> io::Result<Step> {
        let head = encode_start_head(s.run, &s.key);
        let off = self.record(START, [&head, &s.input]).await?;
        Ok(Step::new(off, 0, Kind::Start, s.input.len() as u32))
    }

    pub(super) async fn entry(&mut self, run: u128, r: &Record, at: u64) -> io::Result<Step> {
        let mut head = encode_entry_head(run, r.seq, r.kind, &r.name, at).to_vec();
        head.extend_from_slice(r.name.as_bytes());
        let off = self.record(ENTRY, [&head, &r.data]).await?;
        let len = r.name.len() + r.data.len();
        Ok(Step::new(off, r.seq, r.kind, len as u32))
    }

    pub(super) async fn message(&mut self, id: u64, run: u128, m: &Message) -> io::Result<Msg> {
        let head = encode_message_head(id, run, &m.topic, m.key.as_deref());
        let off = self.record(MESSAGE, [&head, &m.data]).await?;
        Ok(Msg {
            run,
            off,
            topic: m.topic.as_str().into(),
            key: m.key.as_deref().map(Into::into),
            len: m.data.len() as u32,
        })
    }

    /// Ends the batch that starts at `start`.
    pub(super) async fn commit(&mut self, start: u64) -> io::Result<()> {
        self.short(COMMIT, &start.to_le_bytes()).await
    }
}

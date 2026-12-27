//! Signed receipts ([`Builder::receipts`](crate::Builder::receipts)): each
//! answer gets a number in its `giong-receipt` header and, when it ends, a
//! leaf: the SHA-256 of the request and of the answer the client got, the
//! model and the engine, the tokens, the time. Once a second the gateway
//! puts the leaves of that second in a Merkle tree (RFC 6962's hashing) and
//! signs its root once with ML-DSA-65; `GET /v1/receipts/{n}` gives a
//! receipt with its path to the root and the signature, which anyone with
//! the public key checks offline (`giong-gateway verify-receipt`).
//!
//! The cost on the path of a request is two SHA-256 runs (request and
//! answer) and a short lock; the tree and the signature are made once a
//! second on a blocking thread. The tree is kept whole with its batch, so
//! a receipt's path is read from it, off the lock.
//!
//! A number names one answer for good: the next receipt and batch numbers
//! are kept in `numbers.json` in the log folder, written (in place, in
//! one write) and synced before a number is given (some two million
//! receipt numbers ahead, by the task that signs), and a gateway started
//! again goes on from there. One gateway writes a log folder at a time.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use giong_tls::sibling::{
    mldsa65_public_key_from_pem, mldsa65_spki_pem, mldsa65_verify, MlDsa65Key, Sha256,
};

use crate::error::{Error, ErrorKind};

/// The receipts kept in memory for `GET /v1/receipts/{n}`, the most
/// recent; older ones are only in the log.
pub(crate) const KEPT: usize = 100_000;
/// How often the leaves so far are put in a tree and signed.
const BATCH_EVERY: Duration = Duration::from_secs(1);
/// The ML-DSA context of every signature: a signature of the gateway is no
/// signature of anything else.
const CONTEXT: &[u8] = b"giong-gateway receipts";
const LEAF_TAG: &[u8] = b"giong-receipts/v1 leaf\0";
const ROOT_TAG: &[u8] = b"giong-receipts/v1 root\0";
/// The log's file in the log folder, one JSON line per signed batch.
const LOG_FILE: &str = "receipts.jsonl";
/// The public key's file in the log folder, a PEM SubjectPublicKeyInfo.
const PUBLIC_KEY_FILE: &str = "public-key.pem";
/// The file in the log folder that holds the next receipt and batch
/// numbers, so that a gateway started again goes on where the last one
/// stopped.
const NUMBERS_FILE: &str = "numbers.json";
/// How many receipt numbers are always set aside in [`NUMBERS_FILE`]
/// ahead of the next one, at least, as long as the task that signs keeps
/// up: it sets twice as many aside whenever fewer are left, once a second,
/// so no worker writes the file while fewer than this many answers begin
/// in a second. A gateway started again skips at most twice as many.
const RESERVE: u64 = 1 << 20;
/// The length of [`NUMBERS_FILE`]: its JSON, then spaces and a newline.
const NUMBERS_LEN: usize = 128;

/// Where the gateway's signed receipts come from and go: the ML-DSA-65
/// private key that signs them and the folder of their log. See
/// [`Builder::receipts`](crate::Builder::receipts).
#[derive(Debug, Clone)]
pub struct Receipts {
    pub(crate) key: PathBuf,
    pub(crate) log: PathBuf,
}

impl Receipts {
    /// Receipts signed with the ML-DSA-65 private key in the PEM file
    /// `key` (PKCS#8, as `openssl genpkey -algorithm ML-DSA-65 -out
    /// receipt-key.pem` writes it, OpenSSL 3.5 or newer), logged in the
    /// folder `log_dir` (made when it is not there). Nothing is read until
    /// the gateway is built.
    pub fn new(key: impl AsRef<Path>, log_dir: impl AsRef<Path>) -> Receipts {
        Receipts {
            key: key.as_ref().to_owned(),
            log: log_dir.as_ref().to_owned(),
        }
    }
}

/// The receipts of a running gateway.
pub(crate) struct Book {
    key: MlDsa65Key,
    key_sha256: [u8; 32],
    /// The log, open to append, and its path for messages. Both files are
    /// opened once, when the gateway is built, and written through what is
    /// open: a process that may open no more files by their paths (a
    /// sandbox) keeps its receipts.
    log: PathBuf,
    log_file: File,
    /// [`NUMBERS_FILE`], and the lock of who writes it.
    numbers: PathBuf,
    numbers_file: File,
    saving: Mutex<()>,
    /// The first number this run of the gateway gave: lower ones are an
    /// earlier run's, in the log only.
    first_id: u64,
    next_id: AtomicU64,
    /// Numbers below this are set aside in [`NUMBERS_FILE`]: a gateway
    /// started again begins here, so no number is ever given twice.
    reserved: AtomicU64,
    next_batch: AtomicU64,
    sealing: AtomicBool,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Leaves not yet in a batch.
    open: Vec<Leaf>,
    batches: VecDeque<Arc<Batch>>,
    kept: usize,
    /// The largest number in a batch no longer kept in memory.
    let_go: u64,
}

/// What one receipt says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Leaf {
    pub(crate) id: u64,
    pub(crate) time_ms: u64,
    pub(crate) status: u16,
    pub(crate) model: Arc<str>,
    pub(crate) engine: Arc<str>,
    pub(crate) request: [u8; 32],
    pub(crate) response: [u8; 32],
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
}

impl Leaf {
    /// The bytes the leaf's hash covers.
    fn bytes(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(160 + self.model.len() + self.engine.len());
        b.extend_from_slice(LEAF_TAG);
        b.extend_from_slice(&self.id.to_be_bytes());
        b.extend_from_slice(&self.time_ms.to_be_bytes());
        b.extend_from_slice(&self.status.to_be_bytes());
        for s in [&*self.model, &*self.engine] {
            b.extend_from_slice(&(s.len() as u32).to_be_bytes());
            b.extend_from_slice(s.as_bytes());
        }
        b.extend_from_slice(&self.request);
        b.extend_from_slice(&self.response);
        b.extend_from_slice(&self.input_tokens.to_be_bytes());
        b.extend_from_slice(&self.output_tokens.to_be_bytes());
        b
    }

    /// RFC 6962's leaf hash: SHA-256 of 0x00 and the leaf.
    fn hash(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(&[0]);
        h.update(&self.bytes());
        h.finish()
    }

    fn write_json(&self, out: &mut String) {
        out.push_str(&format!(
            "\"id\":{},\"time_ms\":{},\"status\":{},\"model\":",
            self.id, self.time_ms, self.status
        ));
        giong_json::write_str(out, &self.model);
        out.push_str(",\"engine\":");
        giong_json::write_str(out, &self.engine);
        out.push_str(&format!(
            ",\"request_sha256\":\"{}\",\"response_sha256\":\"{}\",\"input_tokens\":{},\"output_tokens\":{}",
            hex(&self.request),
            hex(&self.response),
            self.input_tokens,
            self.output_tokens
        ));
    }
}

/// A signed batch of leaves, in the order of their numbers.
struct Batch {
    number: u64,
    time_ms: u64,
    /// The smallest and the largest number of its leaves.
    ids: (u64, u64),
    leaves: Vec<Leaf>,
    /// The tree over the leaves' hashes ([`levels`]), kept whole: a
    /// receipt's path is read from it, not hashed again.
    levels: Vec<Vec<[u8; 32]>>,
    root: [u8; 32],
    signature: Vec<u8>,
}

impl Batch {
    /// The batch's tree and signature: the work of a blocking thread.
    fn seal(key: &MlDsa65Key, number: u64, time_ms: u64, mut leaves: Vec<Leaf>) -> Option<Batch> {
        // Sorted, a receipt is found by its number with a binary search.
        leaves.sort_unstable_by_key(|l| l.id);
        let ids = (leaves.first()?.id, leaves.last()?.id);
        let levels = levels(leaves.iter().map(Leaf::hash).collect());
        let root = *levels.last()?.first()?;
        let signature = key.sign(&root_message(number, time_ms, leaves.len(), &root), CONTEXT)?;
        Some(Batch {
            number,
            time_ms,
            ids,
            leaves,
            levels,
            root,
            signature,
        })
    }

    /// The batch as one line of the log.
    fn log_line(&self, key_sha256: &[u8; 32]) -> String {
        let mut out = String::with_capacity(8 * 1024 + 300 * self.leaves.len());
        out.push_str(&format!(
            "{{\"receipts\":\"giong-receipts/v1\",\"batch\":{},\"batch_time_ms\":{},\"count\":{},\"root\":\"{}\",\"key_sha256\":\"{}\",\"signature\":\"{}\",\"leaves\":[",
            self.number,
            self.time_ms,
            self.leaves.len(),
            hex(&self.root),
            hex(key_sha256),
            hex(&self.signature)
        ));
        for (i, leaf) in self.leaves.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('{');
            leaf.write_json(&mut out);
            out.push('}');
        }
        out.push_str("]}\n");
        out
    }

    /// Receipt `index` of the batch, as `GET /v1/receipts/{n}` answers.
    fn receipt(&self, index: usize, key_sha256: &[u8; 32]) -> String {
        let mut out = String::with_capacity(8 * 1024);
        out.push_str("{\"receipt\":\"giong-receipts/v1\",");
        self.leaves[index].write_json(&mut out);
        out.push_str(&format!(
            ",\"batch\":{},\"batch_time_ms\":{},\"index\":{index},\"count\":{},\"path\":[",
            self.number,
            self.time_ms,
            self.leaves.len()
        ));
        for (i, h) in path(index, &self.levels).iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!("\"{}\"", hex(h)));
        }
        out.push_str(&format!(
            "],\"root\":\"{}\",\"key_sha256\":\"{}\",\"signature\":\"{}\"}}",
            hex(&self.root),
            hex(key_sha256),
            hex(&self.signature)
        ));
        out
    }
}

impl Book {
    /// Reads the key, makes the log folder and writes the public key there.
    pub(crate) fn open(r: &Receipts) -> Result<Book, Error> {
        let fail = |what: String| Error::new(ErrorKind::ReceiptsUnavailable, what);
        let pem = std::fs::read(&r.key)
            .map_err(|e| fail(format!("cannot read the key {}: {e}", r.key.display())))?;
        let key = MlDsa65Key::from_pem(&pem)
            .map_err(|why| fail(format!("the key {}: {why}", r.key.display())))?;
        std::fs::create_dir_all(&r.log).map_err(|e| {
            fail(format!(
                "cannot make the log folder {}: {e}",
                r.log.display()
            ))
        })?;
        let public = r.log.join(PUBLIC_KEY_FILE);
        std::fs::write(&public, mldsa65_spki_pem(key.public_key()))
            .map_err(|e| fail(format!("cannot write {}: {e}", public.display())))?;
        // The log must take lines before the first answer needs it.
        let log = r.log.join(LOG_FILE);
        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .map_err(|e| fail(format!("cannot write to {}: {e}", log.display())))?;
        // Numbers go on where the gateway that wrote the folder last
        // stopped: past every number it may have given.
        let numbers = r.log.join(NUMBERS_FILE);
        let numbers_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&numbers)
            .map_err(|e| fail(format!("cannot write to {}: {e}", numbers.display())))?;
        let mut text = Vec::new();
        (&numbers_file)
            .read_to_end(&mut text)
            .map_err(|e| fail(format!("cannot read {}: {e}", numbers.display())))?;
        let logged = log_file.metadata().map_or(0, |m| m.len());
        let (next_id, next_batch) = if text.is_empty() && logged == 0 {
            (1, 1)
        } else {
            read_numbers(&text).ok_or_else(|| {
                fail(format!(
                    "{} does not hold the next receipt numbers: put back the file the gateway \
                     wrote, or start with an empty log folder",
                    numbers.display()
                ))
            })?
        };
        let book = Book {
            key_sha256: Sha256::digest(key.public_key()),
            key,
            log,
            log_file,
            numbers,
            numbers_file,
            saving: Mutex::new(()),
            first_id: next_id,
            next_id: AtomicU64::new(next_id),
            reserved: AtomicU64::new(next_id.saturating_add(2 * RESERVE)),
            next_batch: AtomicU64::new(next_batch),
            sealing: AtomicBool::new(false),
            state: Mutex::new(State::default()),
        };
        book.save(book.reserved.load(Ordering::Relaxed))
            .map_err(|e| fail(format!("cannot write {}: {e}", book.numbers.display())))?;
        Ok(book)
    }

    /// Writes the next numbers to [`NUMBERS_FILE`], `next_id` the first
    /// receipt number not set aside, and has them on the disk when it
    /// returns. The file is written in place, through the descriptor opened
    /// when the gateway was built, in one write of [`NUMBERS_LEN`] bytes at
    /// its start: within one block of the disk, so the file holds the old
    /// numbers or the new ones, never a mix. (No new file is renamed over
    /// it: a sealed process makes and renames none.) Called with `saving`
    /// held, or before the book is shared.
    fn save(&self, next_id: u64) -> std::io::Result<()> {
        let mut text = format!(
            "{{\"receipts\":\"giong-receipts/v1\",\"next_id\":{next_id},\"next_batch\":{}}}",
            self.next_batch.load(Ordering::Relaxed)
        );
        debug_assert!(text.len() < NUMBERS_LEN);
        while text.len() < NUMBERS_LEN - 1 {
            text.push(' ');
        }
        text.push('\n');
        write_at_start(&self.numbers_file, text.as_bytes())?;
        self.numbers_file.sync_data()
    }

    /// [`Book::save`], a failure told on standard error: receipts go on,
    /// and numbers may repeat after the next start.
    fn save_or_say(&self, next_id: u64) {
        if let Err(e) = self.save(next_id) {
            let _ = writeln!(
                std::io::stderr(),
                "{{\"giong_gateway\":\"receipts\",\"error\":\"cannot write {}: {}\"}}",
                self.numbers.display(),
                e.to_string().replace('"', "'")
            );
        }
    }

    /// The next receipt number. A number is given only once the file says
    /// it is set aside. The task that signs keeps at least [`RESERVE`]
    /// numbers set aside, off the workers ([`Book::save_numbers`]); only
    /// when more than that many answers begin within a second does a
    /// worker write the file itself, here.
    fn next_id(&self) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if id >= self.reserved.load(Ordering::Relaxed) {
            let _saving = self.saving.lock().unwrap_or_else(|e| e.into_inner());
            if id >= self.reserved.load(Ordering::Relaxed) {
                // The file first: no worker sees the new block before it
                // is on the disk.
                let upto = id.saturating_add(1 + RESERVE);
                self.save_or_say(upto);
                self.reserved.store(upto, Ordering::Relaxed);
            }
        }
        id
    }

    /// Writes the next batch number, and sets more receipt numbers aside
    /// when fewer than [`RESERVE`] are left: the work of a blocking
    /// thread, once a second.
    fn save_numbers(&self) {
        let _saving = self.saving.lock().unwrap_or_else(|e| e.into_inner());
        let reserved = self.reserved.load(Ordering::Relaxed);
        let next = self.next_id.load(Ordering::Relaxed);
        let upto = if reserved.saturating_sub(next) < RESERVE {
            next.saturating_add(2 * RESERVE)
        } else {
            reserved
        };
        self.save_or_say(upto);
        self.reserved.store(upto, Ordering::Relaxed);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A receipt for an answer about to begin: its number goes in the
    /// answer's `giong-receipt` header.
    pub(crate) fn begin(
        self: &Arc<Book>,
        request: &[u8],
        model: Arc<str>,
        engine: Arc<str>,
    ) -> Pending {
        Pending {
            book: self.clone(),
            id: self.next_id(),
            request: Sha256::digest(request),
            model,
            engine,
            response: RefCell::new(Sha256::new()),
        }
    }

    fn add(self: &Arc<Book>, leaf: Leaf) {
        self.lock().open.push(leaf);
        if !self.sealing.swap(true, Ordering::Relaxed) {
            giong::spawn(seal_every_second(Sealer(Arc::downgrade(self))));
        }
    }

    /// Receipt `id` as JSON: `GIONG-E4417` when it is not signed yet or no
    /// longer kept.
    pub(crate) fn receipt(&self, id: u64) -> Result<String, Error> {
        // The lock every answer's end takes is held to find the batch
        // only: the receipt is put together after it is let go.
        let (batch, index) = {
            let st = self.lock();
            match st.find(id) {
                Some(found) => found,
                None => return Err(self.missing(&st, id)),
            }
        };
        Ok(batch.receipt(index, &self.key_sha256))
    }

    /// Why there is no receipt `id`.
    fn missing(&self, st: &State, id: u64) -> Error {
        let detail = if st.open.iter().any(|l| l.id == id) {
            return Error::new(
                ErrorKind::NoReceipt,
                format!("receipt {id} is not signed yet: the gateway signs once a second"),
            )
            .retry_after(1.0);
        } else if id == 0 || id >= self.next_id.load(Ordering::Relaxed) {
            format!("no answer has receipt {id} yet")
        } else if id < self.first_id || id <= st.let_go {
            format!(
                "receipt {id} is older than the {KEPT} kept in memory since the gateway \
                 started: if its answer ended, its batch is in {}",
                self.log.display()
            )
        } else {
            // A number given to an answer that has not ended yet (its last
            // bytes may be on their way to the client), or that broke
            // before it ended.
            return Error::new(
                ErrorKind::NoReceipt,
                format!("receipt {id} has no signed answer (yet)"),
            )
            .retry_after(1.0);
        };
        Error::new(ErrorKind::NoReceipt, detail)
    }
}

impl State {
    /// Keeps a signed batch, and gives back the oldest ones that no longer
    /// fit in [`KEPT`] receipts.
    fn keep(&mut self, batch: Batch) -> Vec<Arc<Batch>> {
        let mut old = Vec::new();
        self.kept += batch.leaves.len();
        self.batches.push_back(Arc::new(batch));
        while self.kept > KEPT && self.batches.len() > 1 {
            let gone = self.batches.pop_front().expect("more than one batch");
            self.kept -= gone.leaves.len();
            self.let_go = self.let_go.max(gone.ids.1);
            old.push(gone);
        }
        old
    }

    /// The batch that holds receipt `id`, and its place there.
    fn find(&self, id: u64) -> Option<(Arc<Batch>, usize)> {
        // Batches hold numbers in rising ranges that overlap a little (an
        // answer that took long ends in a later batch): newest first.
        self.batches
            .iter()
            .rev()
            .filter(|batch| (batch.ids.0..=batch.ids.1).contains(&id))
            .find_map(|batch| {
                let i = batch.leaves.binary_search_by_key(&id, |l| l.id).ok()?;
                Some((batch.clone(), i))
            })
    }
}

#[cfg(unix)]
fn write_at_start(file: &File, bytes: &[u8]) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, bytes, 0)
}

#[cfg(windows)]
fn write_at_start(file: &File, bytes: &[u8]) -> std::io::Result<()> {
    let mut at = 0;
    while at < bytes.len() {
        let n = std::os::windows::fs::FileExt::seek_write(file, &bytes[at..], at as u64)?;
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        at += n;
    }
    Ok(())
}

/// The numbers [`NUMBERS_FILE`] holds: the next receipt and the next batch.
fn read_numbers(text: &[u8]) -> Option<(u64, u64)> {
    let doc = giong_json::parse_bytes(text).ok()?;
    let o = doc.as_object()?;
    let n = |k: &str| o.get(k)?.as_u64().filter(|&n| n > 0);
    Some((n("next_id")?, n("next_batch")?))
}

/// A receipt whose answer is on its way: the hash of what the client gets
/// grows as it goes.
pub(crate) struct Pending {
    book: Arc<Book>,
    pub(crate) id: u64,
    request: [u8; 32],
    model: Arc<str>,
    engine: Arc<str>,
    response: RefCell<Sha256>,
}

impl Pending {
    /// `piece` of the answer went to the client.
    pub(crate) fn sent(&self, piece: &[u8]) {
        self.response.borrow_mut().update(piece);
    }

    /// The answer ended: its leaf waits for the next batch.
    pub(crate) fn finish(self, status: u16, input_tokens: u64, output_tokens: u64) {
        let leaf = Leaf {
            id: self.id,
            time_ms: unix_ms(),
            status,
            model: self.model,
            engine: self.engine,
            request: self.request,
            response: self.response.into_inner().finish(),
            input_tokens,
            output_tokens,
        };
        self.book.add(leaf);
    }
}

/// The task that signs a book's batches. When it ends, with its runtime or
/// with the gateway, the book is free to start another: a gateway served
/// again in another runtime goes on signing there.
struct Sealer(std::sync::Weak<Book>);

impl Drop for Sealer {
    fn drop(&mut self) {
        if let Some(book) = self.0.upgrade() {
            book.sealing.store(false, Ordering::Relaxed);
        }
    }
}

/// Once a second, signs the leaves that came in, until the gateway is gone.
async fn seal_every_second(sealer: Sealer) {
    loop {
        giong::time::sleep(BATCH_EVERY).await;
        let Some(b) = sealer.0.upgrade() else { return };
        let (leaves, number) = {
            let mut st = b.lock();
            if st.open.is_empty() {
                continue;
            }
            let number = b.next_batch.fetch_add(1, Ordering::Relaxed);
            (std::mem::take(&mut st.open), number)
        };
        let worker = b.clone();
        let sealed = giong::spawn_blocking(move || {
            // The next batch's number is on disk before this batch is in
            // the log: a gateway started again never repeats one.
            worker.save_numbers();
            let batch = Batch::seal(&worker.key, number, unix_ms(), leaves)?;
            let line = batch.log_line(&worker.key_sha256);
            let written = (&worker.log_file).write_all(line.as_bytes());
            if let Err(e) = written {
                // Served from memory still; the log misses this batch.
                let _ = writeln!(
std::io::stderr(),
                    "{{\"giong_gateway\":\"receipts\",\"batch\":{number},\"error\":\"cannot write to {}: {}\"}}",
                    worker.log.display(),
                    e.to_string().replace('"', "'")
                );
            }
            Some(batch)
        })
        .await;
        let Ok(Some(batch)) = sealed else {
            let _ = writeln!(
std::io::stderr(),
                "{{\"giong_gateway\":\"receipts\",\"batch\":{number},\"error\":\"the batch could not be signed (no random bytes)\"}}"
            );
            continue;
        };
        let old = b.lock().keep(batch);
        // Freed off the lock, on a blocking thread: a batch can hold many
        // thousand leaves.
        if !old.is_empty() {
            drop(giong::spawn_blocking(move || drop(old)));
        }
    }
}

/// What a batch's signature signs.
fn root_message(number: u64, time_ms: u64, count: usize, root: &[u8; 32]) -> Vec<u8> {
    let mut m = Vec::with_capacity(ROOT_TAG.len() + 56);
    m.extend_from_slice(ROOT_TAG);
    m.extend_from_slice(&number.to_be_bytes());
    m.extend_from_slice(&time_ms.to_be_bytes());
    m.extend_from_slice(&(count as u64).to_be_bytes());
    m.extend_from_slice(root);
    m
}

fn node(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(&[1]);
    h.update(left);
    h.update(right);
    h.finish()
}

/// The largest power of two below `n` (n > 1).
#[cfg(test)]
fn split(n: usize) -> usize {
    let mut k = 1;
    while k << 1 < n {
        k <<= 1;
    }
    k
}

/// RFC 6962's tree over leaf hashes, level by level: the leaf hashes, then
/// the nodes over each pair of the level below, up to the root alone. A
/// last node without a pair goes up as it is, which gives the same nodes
/// as the RFC's split at the largest power of two below the count (the
/// tests hold the two side by side).
fn levels(leaves: Vec<[u8; 32]>) -> Vec<Vec<[u8; 32]>> {
    let mut levels = vec![leaves];
    loop {
        let below = levels.last().expect("never empty");
        if below.len() <= 1 {
            return levels;
        }
        let above = below
            .chunks(2)
            .map(|pair| match pair {
                [left, right] => node(left, right),
                lone => lone[0],
            })
            .collect();
        levels.push(above);
    }
}

/// RFC 6962's audit path of leaf `m` (2.1.1), leaf side first, read from
/// the tree's [`levels`].
fn path(m: usize, levels: &[Vec<[u8; 32]>]) -> Vec<[u8; 32]> {
    let mut path = Vec::with_capacity(levels.len());
    let mut at = m;
    for level in &levels[..levels.len().saturating_sub(1)] {
        // A last node without a pair has nothing beside it on this level.
        if let Some(beside) = level.get(at ^ 1) {
            path.push(*beside);
        }
        at >>= 1;
    }
    path
}

/// RFC 6962's Merkle tree hash of leaf hashes (2.1), as the RFC writes it.
#[cfg(test)]
fn tree_hash(leaves: &[[u8; 32]]) -> [u8; 32] {
    match leaves.len() {
        0 => Sha256::digest(&[]),
        1 => leaves[0],
        n => {
            let k = split(n);
            node(&tree_hash(&leaves[..k]), &tree_hash(&leaves[k..]))
        }
    }
}

/// RFC 6962's audit path of leaf `m` (2.1.1), leaf side first, as the RFC
/// writes it.
#[cfg(test)]
fn rfc_path(m: usize, leaves: &[[u8; 32]]) -> Vec<[u8; 32]> {
    let n = leaves.len();
    if n <= 1 {
        return Vec::new();
    }
    let k = split(n);
    let mut p = if m < k {
        rfc_path(m, &leaves[..k])
    } else {
        rfc_path(m - k, &leaves[k..])
    };
    p.push(if m < k {
        tree_hash(&leaves[k..])
    } else {
        tree_hash(&leaves[..k])
    });
    p
}

/// The root that leaf hash `leaf`, at `index` of `count`, and its audit
/// path give (RFC 9162, 2.1.3.2); `None` when the path does not fit.
fn root_from_path(index: u64, count: u64, leaf: [u8; 32], path: &[[u8; 32]]) -> Option<[u8; 32]> {
    if index >= count {
        return None;
    }
    let (mut f, mut s) = (index, count - 1);
    let mut r = leaf;
    for p in path {
        if s == 0 {
            return None;
        }
        if f & 1 == 1 || f == s {
            r = node(p, &r);
            if f & 1 == 0 {
                while f & 1 == 0 && f != 0 {
                    f >>= 1;
                    s >>= 1;
                }
            }
        } else {
            r = node(&r, p);
        }
        f >>= 1;
        s >>= 1;
    }
    (s == 0).then_some(r)
}

/// Checks a receipt (`GET /v1/receipts/{n}`'s JSON) against an ML-DSA-65
/// public key in PEM: what it says when it holds, else why not.
pub(crate) fn verify(receipt: &[u8], public_key_pem: &[u8]) -> Result<String, String> {
    let public = mldsa65_public_key_from_pem(public_key_pem)
        .ok_or("the public key file holds no ML-DSA-65 public key (BEGIN PUBLIC KEY)")?;
    let doc = giong_json::parse_bytes(receipt).map_err(|e| format!("not JSON: {e}"))?;
    let o = doc.as_object().ok_or("not a JSON object")?;
    let get = |k: &str| o.get(k).ok_or(format!("no \"{k}\""));
    let num = |k: &str| {
        get(k)?
            .as_u64()
            .ok_or(format!("\"{k}\" is not a whole number"))
    };
    let text = |k: &str| {
        get(k)?
            .as_str()
            .map(str::to_owned)
            .ok_or(format!("\"{k}\" is not a string"))
    };
    let digest = |k: &str| unhex32(&text(k)?).ok_or(format!("\"{k}\" is not 64 hex digits"));
    if text("receipt")? != "giong-receipts/v1" {
        return Err("not a giong-receipts/v1 receipt".into());
    }
    let leaf = Leaf {
        id: num("id")?,
        time_ms: num("time_ms")?,
        status: u16::try_from(num("status")?).map_err(|_| "\"status\" is too large")?,
        model: text("model")?.into(),
        engine: text("engine")?.into(),
        request: digest("request_sha256")?,
        response: digest("response_sha256")?,
        input_tokens: num("input_tokens")?,
        output_tokens: num("output_tokens")?,
    };
    let path: Vec<[u8; 32]> = get("path")?
        .as_array()
        .ok_or("\"path\" is not an array")?
        .iter()
        .map(|v| v.as_str().and_then(unhex32))
        .collect::<Option<_>>()
        .ok_or("\"path\" holds something other than 64 hex digits")?;
    let (batch, batch_time, index, count) = (
        num("batch")?,
        num("batch_time_ms")?,
        num("index")?,
        num("count")?,
    );
    let root = digest("root")?;
    let signature = unhex(&text("signature")?).ok_or("\"signature\" is not hex")?;
    if root_from_path(index, count, leaf.hash(), &path) != Some(root) {
        return Err(format!(
            "the receipt's leaf and path do not lead to its root: the receipt was changed (id {})",
            leaf.id
        ));
    }
    let message = root_message(batch, batch_time, count as usize, &root);
    if !mldsa65_verify(&public, &message, CONTEXT, &signature) {
        return Err(format!(
            "the root of batch {batch} is not signed by this key (key {} signs it, by the receipt)",
            text("key_sha256").unwrap_or_default()
        ));
    }
    Ok(format!(
        "ok: receipt {} (batch {batch}, {} of {count}) of model {}, engine {}, status {}, \
         {} tokens in, {} out, at {} ms since 1970: signed by key {}",
        leaf.id,
        index + 1,
        leaf.model,
        leaf.engine,
        leaf.status,
        leaf.input_tokens,
        leaf.output_tokens,
        leaf.time_ms,
        hex(&Sha256::digest(&public))
    ))
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(char::from(DIGITS[usize::from(b >> 4)]));
        s.push(char::from(DIGITS[usize::from(b & 15)]));
    }
    s
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    s.as_bytes()
        .chunks(2)
        .map(|p| {
            let d = |c: u8| (c as char).to_digit(16);
            Some((d(p[0])? * 16 + d(p[1])?) as u8)
        })
        .collect()
}

fn unhex32(s: &str) -> Option<[u8; 32]> {
    unhex(s)?.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(id: u64) -> Leaf {
        Leaf {
            id,
            time_ms: 1_766_000_000_000 + id,
            status: 200,
            model: "qwen3".into(),
            engine: "http://127.0.0.1:8080".into(),
            request: Sha256::digest(format!("request {id}").as_bytes()),
            response: Sha256::digest(format!("answer {id}").as_bytes()),
            input_tokens: 100 + id,
            output_tokens: 20,
        }
    }

    /// The key of giong-tls's tests (an OpenSSL 3.5 ML-DSA-65 key).
    const KEY: &[u8] = include_bytes!("../../giong-tls/tests/data/mldsa/client.key");

    #[test]
    fn every_leaf_of_trees_of_every_size_up_to_33_has_a_path_to_the_root() {
        for n in 1..=33u64 {
            let hashes: Vec<[u8; 32]> = (0..n).map(|i| leaf(i).hash()).collect();
            let root = tree_hash(&hashes);
            // The tree kept level by level is the RFC's.
            let levels = levels(hashes.clone());
            assert_eq!(levels.last().unwrap(), &[root], "{n} leaves");
            for m in 0..n {
                let p = path(m as usize, &levels);
                assert_eq!(p, rfc_path(m as usize, &hashes), "leaf {m} of {n}");
                assert_eq!(root_from_path(m, n, hashes[m as usize], &p), Some(root));
                // The path of another leaf, or another place, does not fit.
                if n > 1 {
                    let other = (m + 1) % n;
                    assert_ne!(root_from_path(other, n, hashes[m as usize], &p), Some(root));
                }
            }
        }
    }

    #[test]
    fn a_tree_of_two_is_rfc_6962s() {
        let (a, b) = (leaf(1).hash(), leaf(2).hash());
        assert_eq!(tree_hash(&[a, b]), node(&a, &b));
        assert_eq!(tree_hash(&[a]), a);
    }

    #[test]
    fn a_signed_receipt_verifies_and_any_change_to_it_does_not() {
        let key = MlDsa65Key::from_pem(KEY).unwrap();
        let public_pem = mldsa65_spki_pem(key.public_key());
        let key_sha256 = Sha256::digest(key.public_key());
        let batch = Batch::seal(&key, 9, 1_766_000_001_000, (1..=5).map(leaf).collect()).unwrap();
        for i in 0..5 {
            let receipt = batch.receipt(i, &key_sha256);
            let ok = verify(receipt.as_bytes(), public_pem.as_bytes()).unwrap();
            assert!(ok.starts_with(&format!("ok: receipt {}", i + 1)), "{ok}");
        }
        let receipt = batch.receipt(2, &key_sha256);
        for (from, to) in [
            ("\"output_tokens\":20", "\"output_tokens\":21"),
            ("\"status\":200", "\"status\":500"),
            ("\"model\":\"qwen3\"", "\"model\":\"qwen4\""),
            ("\"batch\":9", "\"batch\":10"),
            ("\"index\":2", "\"index\":3"),
        ] {
            let changed = receipt.replace(from, to);
            assert_ne!(changed, receipt);
            assert!(
                verify(changed.as_bytes(), public_pem.as_bytes()).is_err(),
                "{from} -> {to}"
            );
        }
        // Another public key.
        let wrong = mldsa65_spki_pem(&[3; 1952]);
        let why = verify(receipt.as_bytes(), wrong.as_bytes()).unwrap_err();
        assert!(why.contains("not signed by this key"), "{why}");
    }

    #[test]
    fn the_log_line_holds_every_leaf_and_the_signature() {
        let key = MlDsa65Key::from_pem(KEY).unwrap();
        let batch = Batch::seal(&key, 1, 5, (1..=3).map(leaf).collect()).unwrap();
        let line = batch.log_line(&Sha256::digest(key.public_key()));
        assert!(line.ends_with("]}\n"));
        let doc = giong_json::parse_bytes(line.as_bytes()).unwrap();
        let o = doc.as_object().unwrap();
        assert_eq!(o.get("count").unwrap().as_u64(), Some(3));
        assert_eq!(o.get("leaves").unwrap().as_array().unwrap().len(), 3);
        assert_eq!(
            o.get("signature").unwrap().as_str().unwrap().len(),
            2 * batch.signature.len()
        );
    }

    #[test]
    fn a_receipt_is_found_in_overlapping_batches_and_the_oldest_are_let_go() {
        let (book, dir) = book_in("overlapping");
        book.next_id.store(10, Ordering::Relaxed);
        // Answer 3 took long: it ended in the batch after 4 and 5.
        let first = Batch::seal(&book.key, 1, 1, [5, 1, 4, 2].map(leaf).to_vec()).unwrap();
        let second = Batch::seal(&book.key, 2, 2, [6, 3, 7].map(leaf).to_vec()).unwrap();
        assert_eq!((first.ids, second.ids), ((1, 5), (3, 7)));
        {
            let mut st = book.lock();
            assert!(st.keep(first).is_empty());
            assert!(st.keep(second).is_empty());
            st.open.push(leaf(8));
        }
        let public = mldsa65_spki_pem(book.key.public_key());
        for id in 1..=7 {
            let r = book.receipt(id).unwrap();
            let said = verify(r.as_bytes(), public.as_bytes()).unwrap();
            assert!(said.starts_with(&format!("ok: receipt {id} ")), "{said}");
        }
        let not_yet = book.receipt(8).unwrap_err();
        assert_eq!(not_yet.kind(), ErrorKind::NoReceipt);
        assert_eq!(not_yet.retry_after_secs(), Some(1));
        let not_ended = book.receipt(9).unwrap_err();
        assert!(not_ended.detail().contains("no signed answer"));
        assert_eq!(not_ended.retry_after_secs(), Some(1));
        assert!(book.receipt(10).unwrap_err().detail().contains("yet"));
        // The oldest batch is let go when more than `KEPT` are held.
        {
            let mut st = book.lock();
            st.kept = KEPT;
            let third = Batch::seal(&book.key, 3, 3, vec![leaf(8)]).unwrap();
            let gone = st.keep(third);
            assert_eq!(gone.len(), 1);
            assert_eq!((gone[0].ids, st.let_go), ((1, 5), 5));
        }
        let old = book.receipt(2).unwrap_err();
        assert!(old.detail().contains("older than"), "{old}");
        assert_eq!(old.retry_after_secs(), None);
        assert!(book.receipt(6).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A book on a folder of its own in the temporary directory, with the
    /// tests' key; the folder, to remove.
    fn book_in(name: &str) -> (Book, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "giong-gateway-receipts-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("key.pem");
        std::fs::write(&key, KEY).unwrap();
        let book = Book::open(&Receipts::new(&key, dir.join("log"))).unwrap();
        (book, dir)
    }

    #[test]
    fn a_gateway_started_again_goes_on_after_every_number_it_gave() {
        let dir = std::env::temp_dir().join(format!(
            "giong-gateway-receipt-numbers-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("key.pem");
        std::fs::write(&key, KEY).unwrap();
        let receipts = Receipts::new(&key, dir.join("log"));
        let first = Book::open(&receipts).unwrap();
        assert_eq!((first.next_id(), first.next_id()), (1, 2));
        // Two batches signed, as the task that signs does it.
        first.next_batch.fetch_add(2, Ordering::Relaxed);
        first.save_numbers();
        // Plenty of numbers were left: none more are set aside.
        assert_eq!(first.reserved.load(Ordering::Relaxed), 2 * RESERVE + 1);
        let file = || read_numbers(&std::fs::read(dir.join("log").join(NUMBERS_FILE)).unwrap());
        assert_eq!(file(), Some((2 * RESERVE + 1, 3)));
        // With fewer than `RESERVE` left, the task that signs sets more
        // aside.
        first.next_id.store(RESERVE + 2, Ordering::Relaxed);
        first.save_numbers();
        assert_eq!(file(), Some((3 * RESERVE + 2, 3)));
        // A worker that runs past them sets the next ones aside itself,
        // before it gives the number.
        let past = first.reserved.load(Ordering::Relaxed);
        first.next_id.store(past, Ordering::Relaxed);
        assert_eq!(first.next_id(), past);
        assert_eq!(first.reserved.load(Ordering::Relaxed), past + 1 + RESERVE);
        assert_eq!(file(), Some((past + 1 + RESERVE, 3)));
        drop(first);
        // Started again: past every number that may have been given.
        let again = Book::open(&receipts).unwrap();
        assert_eq!(again.next_id(), past + 1 + RESERVE);
        assert_eq!(again.next_batch.load(Ordering::Relaxed), 3);
        let old = again.receipt(2).unwrap_err();
        assert!(old.detail().contains("older than"), "{old}");
        // The file is one block, the numbers then spaces.
        let text = std::fs::read(dir.join("log").join(NUMBERS_FILE)).unwrap();
        assert_eq!(text.len(), NUMBERS_LEN);
        assert!(text.ends_with(b" \n"));
        drop(again);
        // A file that is not the gateway's is refused, not started over;
        // so is an empty one beside a log that holds batches.
        std::fs::write(dir.join("log").join(NUMBERS_FILE), b"{}").unwrap();
        let e = Book::open(&receipts).err().unwrap();
        assert_eq!(e.kind(), ErrorKind::ReceiptsUnavailable);
        assert!(e.detail().contains("numbers.json"), "{e}");
        std::fs::write(dir.join("log").join(NUMBERS_FILE), b"").unwrap();
        std::fs::write(dir.join("log").join(LOG_FILE), b"{}\n").unwrap();
        assert!(Book::open(&receipts).is_err());
        // Both empty: a folder not used yet.
        std::fs::write(dir.join("log").join(LOG_FILE), b"").unwrap();
        assert_eq!(Book::open(&receipts).unwrap().next_id(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hex_round_trips() {
        let d = Sha256::digest(b"x");
        assert_eq!(unhex32(&hex(&d)), Some(d));
        assert_eq!(unhex("0g"), None);
        assert_eq!(unhex("abc"), None);
    }
}

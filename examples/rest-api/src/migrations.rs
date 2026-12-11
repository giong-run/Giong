//! The migrations: every `migrations/NNNN_name.sql`, embedded at build time
//! by `build.rs`, applied in order when the service starts, each once.
//!
//! A file is recorded in the `giong_migrations` table exactly as
//! `giong db migrate` records it (version, name, SHA-256 of the file), so
//! the two take turns: a file applied by one is never applied again by the
//! other, and an applied file that was changed afterwards is refused by
//! both. Add a migration with `giong db new <name>`: `giong dev` builds and
//! starts the service again when you save it, which applies it. A file
//! with no statement yet (only comments, as `giong db new` writes it) waits
//! until it has one; write a file whole before saving it, since once
//! applied it may not change.
//!
//! Copies of the service that start at once (replicas of a deployment,
//! the old and the new build during `giong dev`'s swap) take turns: each
//! holds a lock in the database for the whole step, so a file is applied
//! by one copy only, and the others find it recorded. A copy waits for the
//! lock at most [`LOCK_WAIT`].
//!
//! Each file runs in a transaction with its record, so a file that fails
//! leaves nothing of itself behind; a file whose first line is
//! `-- giong:no-transaction` (for `CREATE INDEX CONCURRENTLY`) runs
//! statement by statement outside one, as psql runs it for
//! `giong db migrate`. The lock is the session advisory lock
//! [`lock_key`]`("giong_migrations")`, on a connection of its own: point
//! `DATABASE_URL` at the server, or at a pooler in session mode.

use std::time::{Duration, Instant};

use giong_postgres::{Client, Config, Error};

/// One file of `migrations/`.
pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub file: &'static str,
    pub sql: &'static str,
}

/// Every file of `migrations/`, by version.
pub const MIGRATIONS: &[Migration] = include!(concat!(env!("OUT_DIR"), "/migrations.rs"));

/// The table `giong db migrate` keeps.
pub const TABLE: &str = "giong_migrations";

/// How long a copy of the service waits for the copy that holds the lock
/// (applying the migrations) before it gives up.
pub const LOCK_WAIT: Duration = Duration::from_secs(60);

/// Applies the migrations that are not applied yet, in order, and gives
/// their file names, on a connection of its own, closed at the end.
pub async fn apply(config: &Config) -> Result<Vec<&'static str>, String> {
    apply_to(config, MIGRATIONS, TABLE).await
}

/// [`apply`] with other migrations, recorded in another table (the tests
/// use it, to leave `giong_migrations` alone).
pub async fn apply_to(
    config: &Config,
    migrations: &[Migration],
    table: &str,
) -> Result<Vec<&'static str>, String> {
    let mut client = Client::connect(config)
        .await
        .map_err(|e| format!("connecting to apply the migrations: {e}"))?;
    lock(&client, table).await?;
    let result = apply_locked(&mut client, migrations, table).await;
    // Closing the connection would let the lock go too; this says so at once.
    let unlocked = unlock(&client, table).await;
    let applied = result?;
    unlocked.map_err(|e| format!("letting the migration lock go: {e}"))?;
    Ok(applied)
}

/// Waits until this copy holds the migration lock, at most [`LOCK_WAIT`].
async fn lock(client: &Client, table: &str) -> Result<(), String> {
    let waited = Instant::now();
    loop {
        let row = client
            .query_one("SELECT pg_try_advisory_lock($1)", &[&lock_key(table)])
            .await
            .map_err(|e| format!("taking the migration lock: {e}"))?;
        let taken: bool = row.get(0).map_err(|e| e.to_string())?;
        if taken {
            return Ok(());
        }
        if waited.elapsed() >= LOCK_WAIT {
            return Err(format!(
                "another copy of the service has held the migration lock for {}s (advisory \
                 lock {} of this database): it is still applying migrations/, or a session \
                 holds the lock (SELECT pid FROM pg_locks WHERE locktype = 'advisory'). Wait \
                 for it, then start again",
                LOCK_WAIT.as_secs(),
                lock_key(table)
            ));
        }
        giong::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn unlock(client: &Client, table: &str) -> Result<(), Error> {
    let sql = "SELECT pg_advisory_unlock($1)";
    client.query_one(sql, &[&lock_key(table)]).await.map(drop)
}

/// The advisory lock of the migrations recorded in `table`: the first 8
/// bytes of the SHA-256 of its name, so every copy of every version of the
/// service agrees on it.
pub fn lock_key(table: &str) -> i64 {
    u64::from_str_radix(&checksum(table)[..16], 16).unwrap() as i64
}

/// Applies what is pending, holding the lock: reads the records once (no
/// other copy writes them meanwhile), then runs each file.
async fn apply_locked(
    client: &mut Client,
    migrations: &[Migration],
    table: &str,
) -> Result<Vec<&'static str>, String> {
    let create = format!(
        "CREATE TABLE IF NOT EXISTS {table} (version BIGINT PRIMARY KEY, \
         name VARCHAR(255) NOT NULL, checksum CHAR(64) NOT NULL, \
         applied_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP)"
    );
    client
        .batch_execute(&create)
        .await
        .map_err(|e| format!("creating {table}: {e}"))?;
    let rows = client
        .query(&format!("SELECT version, checksum FROM {table}"), &[])
        .await
        .map_err(|e| format!("reading {table}: {e}"))?;
    let mut recorded = Vec::with_capacity(rows.len());
    for row in &rows {
        let version: i64 = row.get(0).map_err(|e| e.to_string())?;
        let checksum: String = row.get(1).map_err(|e| e.to_string())?;
        recorded.push((version, checksum));
    }
    let record = format!("INSERT INTO {table} (version, name, checksum) VALUES ($1, $2, $3)");
    let mut applied = Vec::new();
    for m in migrations {
        if blank(m.sql) {
            continue;
        }
        let checksum = checksum(m.sql);
        match recorded.iter().find(|(v, _)| *v == m.version) {
            Some((_, c)) if *c == checksum => continue,
            Some(_) => return Err(changed(m)),
            None => {}
        }
        let fail = |e: Error| failed(m, &e);
        if no_transaction(m.sql) {
            for statement in statements(m.sql) {
                client.batch_execute(statement).await.map_err(fail)?;
            }
            client
                .execute(&record, &[&m.version, &m.name, &checksum])
                .await
                .map_err(fail)?;
        } else {
            let tx = client.transaction().await.map_err(fail)?;
            tx.batch_execute(m.sql).await.map_err(fail)?;
            tx.commit_after(&record, &[&m.version, &m.name, &checksum])
                .await
                .map_err(fail)?;
        }
        applied.push(m.file);
    }
    Ok(applied)
}

/// The statements of a file, split at the `;` that end them as psql splits
/// them: not inside quotes, `$tag$` bodies or comments. Blank ones are
/// left out.
pub fn statements(sql: &str) -> Vec<&str> {
    let b = sql.as_bytes();
    let ident = |i: usize| i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_');
    let (mut out, mut start, mut i) = (Vec::new(), 0, 0);
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' => {
                let quote = b[i];
                // E'...' strings take backslash escapes.
                let escapes = quote == b'\''
                    && i > 0
                    && matches!(b[i - 1], b'E' | b'e')
                    && (i < 2 || !ident(i - 2));
                i += 1;
                while i < b.len() && b[i] != quote {
                    i += if escapes && b[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let mut depth = 0;
                while i < b.len() {
                    if b[i..].starts_with(b"/*") {
                        depth += 1;
                        i += 1;
                    } else if b[i..].starts_with(b"*/") {
                        depth -= 1;
                        i += 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    i += 1;
                }
            }
            b'$' if i == 0 || !ident(i - 1) => {
                // `$tag$` or `$$`; `$1` is a parameter, not a quote.
                let mut end = i + 1;
                if end < b.len() && !b[end].is_ascii_digit() {
                    while ident(end) {
                        end += 1;
                    }
                }
                if b.get(end) == Some(&b'$') {
                    let tag = &sql[i..=end];
                    i = match sql[end + 1..].find(tag) {
                        Some(at) => end + at + tag.len(),
                        None => b.len(),
                    };
                }
            }
            b';' => {
                out.push(&sql[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(&sql[start.min(b.len())..]);
    out.retain(|s| !blank(s));
    out
}

/// Whether a file has no statement yet: only blank lines and comments.
fn blank(sql: &str) -> bool {
    sql.lines()
        .all(|l| l.trim().is_empty() || l.trim().starts_with("--"))
}

/// Whether a file runs outside a transaction, as its first line asks.
fn no_transaction(sql: &str) -> bool {
    sql.lines().next().map(str::trim) == Some("-- giong:no-transaction")
}

/// The refusal of an applied file that was changed afterwards.
fn changed(m: &Migration) -> String {
    let reset = "giong db reset --yes";
    format!(
        "GIONG-E5043: migrations/{} changed after it was applied: undo the change and write \
         the new SQL as a new migration (giong db new <name>), or, in development, start from \
         an empty database ({reset})",
        m.file
    )
}

/// A file the database refused, and what was left of it.
fn failed(m: &Migration, e: &dyn std::fmt::Display) -> String {
    let left = if no_transaction(m.sql) {
        "the statements before the failing one stay applied (the file runs outside a \
         transaction): undo them, or make the file safe to run again (IF NOT EXISTS)"
    } else {
        "nothing of it was applied (it ran in a transaction)"
    };
    format!(
        "GIONG-E5044: migrations/{} failed: {e}; {left}. Fix it and start again",
        m.file
    )
}

/// The SHA-256 of a file, in lower-case hex: what `giong db migrate`
/// records.
pub fn checksum(sql: &str) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = sql.as_bytes().to_vec();
    let bits = (msg.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(s0.wrapping_add(maj));
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

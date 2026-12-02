// Bun counterpart of bench-postgres-copy (bench/postgres-copy.sh): Bun.SQL,
// one connection.
//
//   bun bun.js <url> copy-in <file>
//   bun bun.js <url> copy-out
//   bun bun.js <url> insert <file> <rows> <rows-per-statement> <tasks>
//   bun bun.js <url> query <point|list|insert> <count> <tasks>
//
// Prints the same line as the Rust client.
import { SQL } from "bun";
import { readFileSync } from "fs";

const [url, mode, ...rest] = process.argv.slice(2);
const sql = new SQL({ url, max: 1 });

function cpuSecs() {
  const u = process.cpuUsage();
  return (u.user + u.system) / 1e6;
}
function peakRssMib() {
  const s = readFileSync("/proc/self/status", "utf8");
  const m = s.match(/VmHWM:\s+(\d+)/);
  return Number(m[1]) / 1024;
}

await sql`SELECT 1`;
const cpu0 = cpuSecs();
const t0 = performance.now();
let bytes = 0, rows = 0;

if (mode === "copy-in") {
  const file = Bun.file(rest[0]);
  bytes = file.size;
  await file.stream().pipeTo(sql`COPY copy_bench FROM STDIN`.writable());
  rows = Number((await sql`SELECT count(*)::int8 AS n FROM copy_bench`)[0].n);
} else if (mode === "copy-out") {
  for await (const chunk of sql`COPY copy_bench TO STDOUT`.readable()) {
    bytes += chunk.byteLength;
  }
} else if (mode === "insert") {
  const [path, nrows, per, tasks] = [rest[0], +rest[1], +rest[2], +rest[3]];
  const lines = readFileSync(path, "utf8").split("\n").slice(0, nrows);
  const recs = lines.map((l) => {
    const f = l.split("\t");
    return { id: f[0], name: f[1], email: f[2], score: Number(f[3]), created: f[4] };
  });
  const batches = Math.floor(recs.length / per);
  for (let i = 0; i < batches * per; i++) bytes += lines[i].length + 1;
  let next = 0;
  async function worker() {
    while (next < batches) {
      const i = next++;
      const batch = recs.slice(i * per, (i + 1) * per);
      const r = await sql`INSERT INTO copy_bench ${sql(batch, "id", "name", "email", "score", "created")}`;
      rows += r.count;
    }
  }
  await Promise.all(Array.from({ length: tasks }, worker));
} else if (mode === "query") {
  const [kind, count, tasks] = [rest[0], +rest[1], +rest[2]];
  let next = 0, sum = 0;
  async function worker() {
    while (next < count) {
      const i = next++;
      const id = (i % 9900) + 1;
      if (kind === "point") {
        for (const r of await sql`SELECT id, name, email, created_at FROM bench_users WHERE id = ${id}`)
          sum += Number(r.id) + r.name.length + r.email.length + (r.created_at > 0);
      } else if (kind === "list") {
        for (const r of await sql`SELECT id, name, email, created_at FROM bench_users WHERE id > ${id} ORDER BY id LIMIT 100`)
          sum += Number(r.id) + r.name.length + r.email.length + (r.created_at > 0);
      } else {
        sum += (await sql`INSERT INTO bench_inserts (name, email) VALUES (${"user"}, ${"user@example.com"})`).count;
      }
    }
  }
  await Promise.all(Array.from({ length: tasks }, worker));
  rows = count;
}
const secs = (performance.now() - t0) / 1000;
console.log(`secs=${secs.toFixed(3)} bytes=${bytes} rows=${rows} cpu_s=${(cpuSecs() - cpu0).toFixed(4)} rss_mib=${peakRssMib().toFixed(1)}`);
await sql.close();

// The 5-step workflow on DBOS Transact for TypeScript, driven in-process,
// mirroring dbos/bench.py: plain = registerStep returning v + 1; tx = a
// node-postgres datasource transaction running the same UPDATE, with its
// record in the same transaction, at READ COMMITTED like giong.
// Usage: node bench.mjs MODE NSTEPS CONC SECS WARMUP
import { DBOS } from "@dbos-inc/dbos-sdk";
import { NodePostgresDataSource } from "@dbos-inc/node-pg-datasource";

const [mode, nsteps, conc, secs, warmup] = process.argv.slice(2);
const N = +nsteps, CONC = +conc, SECS = +secs, WARM = +warmup;
const PG = "postgresql://postgres@127.0.0.1:5433/";
const ACCOUNTS = 10000;
const account = (i, s) => Number((BigInt(i) * 2654435761n + BigInt(s)) % BigInt(ACCOUNTS));

DBOS.setConfig({ name: "durable-bench", systemDatabaseUrl: PG + "dbos_sys", systemDatabasePoolSize: CONC + 10, logLevel: "warn" });
await NodePostgresDataSource.initializeDBOSSchema({ connectionString: PG + "dbos_app" });
const ds = new NodePostgresDataSource("app", { connectionString: PG + "dbos_app", max: CONC + 10 });

const plainStep = DBOS.registerStep(async (v) => v + 1, { name: "plain" });
const txStep = ds.registerTransaction(async (acct) => {
  const r = await ds.client.query("UPDATE accounts SET balance = balance + 1 WHERE id = $1 RETURNING balance", [acct]);
  return Number(r.rows[0].balance);
}, { name: "tx", isolationLevel: "READ COMMITTED" });
const wf = DBOS.registerWorkflow(async (i, n) => {
  let v = i;
  for (let s = 0; s < n; s++) v = mode === "tx" ? await txStep(account(i, s)) : await plainStep(v);
  return v;
}, { name: "wf" });

await DBOS.launch();
{
  const pg = (await import("pg")).default;
  const c = new pg.Client({ connectionString: PG + "dbos_app" });
  await c.connect();
  await c.query("CREATE TABLE IF NOT EXISTS accounts (id INT PRIMARY KEY, balance BIGINT NOT NULL)");
  await c.query(`INSERT INTO accounts SELECT g, 0 FROM generate_series(0, ${ACCOUNTS - 1}) g ON CONFLICT DO NOTHING`);
  await c.end();
}
const t0 = performance.now(), warmEnd = t0 + WARM * 1000, end = warmEnd + SECS * 1000;
const lat = [];
async function client(c) {
  let k = 0;
  while (true) {
    const t = performance.now();
    if (t >= end) return;
    await wf(c * 1e9 + k++, N);
    const done = performance.now();
    if (t >= warmEnd && done <= end) lat.push((done - t) * 1000);
  }
}
await Promise.all([...Array(CONC).keys()].map(client));
lat.sort((a, b) => a - b);
const p = (q) => (lat.length ? Math.round(lat[Math.floor((lat.length - 1) * q)]) : 0);
console.log(JSON.stringify({ system: "dbos-ts", journal: "dbos-sdk-5.7.0", steps: mode, nsteps: N, conc: CONC, secs: SECS,
  workflows: lat.length, wf_per_s: +(lat.length / SECS).toFixed(1), p50_us: p(0.5), p90_us: p(0.9), p99_us: p(0.99) }));
await DBOS.shutdown();
process.exit(0);

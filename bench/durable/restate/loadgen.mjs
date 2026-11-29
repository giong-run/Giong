// Closed-loop load: CONC clients call the Restate ingress back to back.
// Prints one JSON line like the giong benchmark. Its own CPU is not counted.
import { Agent, request } from "undici";
const [mode, n, conc, secs, warmup] = process.argv.slice(2);
const N = +n, CONC = +conc, SECS = +secs, WARM = +warmup;
const agent = new Agent({ connections: CONC + 4, pipelining: 1 });
const t0 = performance.now();
const warmEnd = t0 + WARM * 1000, end = warmEnd + SECS * 1000;
const lat = [];
let failures = 0;
async function client(c) {
  let i = 0;
  while (true) {
    const t = performance.now();
    if (t >= end) return;
    const id = c * 1e9 + i++;
    const res = await request(`http://127.0.0.1:8080/Bench/${mode}`, {
      method: "POST", dispatcher: agent,
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ id, n: N }),
    });
    const body = await res.body.text();
    if (res.statusCode !== 200) { failures++; if (failures < 3) console.error(res.statusCode, body); }
    const done = performance.now();
    if (t >= warmEnd && done <= end) lat.push((done - t) * 1000);
  }
}
await Promise.all([...Array(CONC).keys()].map(client));
lat.sort((a, b) => a - b);
const p = (q) => (lat.length ? Math.round(lat[Math.floor((lat.length - 1) * q)]) : 0);
console.log(JSON.stringify({ system: "restate", journal: "restate-1.8.1", steps: mode, nsteps: N, conc: CONC,
  secs: SECS, workflows: lat.length, wf_per_s: +(lat.length / SECS).toFixed(1),
  p50_us: p(0.5), p90_us: p(0.9), p99_us: p(0.99), failures }));
process.exit(0);

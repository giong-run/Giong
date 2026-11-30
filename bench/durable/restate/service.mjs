// The 5-step workflow as a Restate service: each step is a ctx.run, which
// Restate journals (and acknowledges durably) before the handler goes on.
// plain: the step returns v + 1. tx: the step runs the same UPDATE as the
// giong benchmark, in its own PostgreSQL transaction (autocommit).
process.title = "restate-svc";
import * as restate from "@restatedev/restate-sdk";
import pg from "pg";

const pool = new pg.Pool({
  connectionString: process.env.PG ?? "postgres://postgres@127.0.0.1:5433/postgres",
  max: 80,
});
const ACCOUNTS = 10000;
const account = (id, s) => Number((BigInt(id) * 2654435761n + BigInt(s)) % BigInt(ACCOUNTS));

const bench = restate.service({
  name: "Bench",
  handlers: {
    plain: async (ctx, req) => {
      let v = req.id;
      for (let s = 0; s < req.n; s++) {
        v = await ctx.run(`s${s}`, async () => v + 1);
      }
      return v;
    },
    tx: async (ctx, req) => {
      let v = 0;
      for (let s = 0; s < req.n; s++) {
        v = await ctx.run(`s${s}`, async () => {
          const r = await pool.query(
            "UPDATE accounts SET balance = balance + 1 WHERE id = $1 RETURNING balance",
            [account(req.id, s)],
          );
          return Number(r.rows[0].balance);
        });
      }
      return v;
    },
  },
});

restate.serve({ services: [bench], port: 9080 });

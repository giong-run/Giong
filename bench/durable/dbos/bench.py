"""The 5-step workflow on DBOS Transact (Python), driven in-process.

plain: each @DBOS.step returns v + 1. tx: each step is a datasource
transaction running the same UPDATE as the giong benchmark, with its record
in the same transaction (DBOS's own design), at READ COMMITTED like giong.
Closed loop: CONC asyncio clients start workflows back to back. Prints one
JSON line like the giong benchmark. Usage: bench.py MODE NSTEPS CONC SECS WARMUP
"""
import asyncio, json, sys, time

import sqlalchemy as sa
from dbos import DBOS, DBOSConfig
from dbos._datasource import AsyncSQLAlchemyDatasource

PG = "postgresql://postgres@127.0.0.1:5433/"
ACCOUNTS = 10000
mode, nsteps, conc, secs, warmup = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4]), int(sys.argv[5])

config: DBOSConfig = {
    "name": "durable-bench",
    "system_database_url": PG + "dbos_sys",
    "sys_db_pool_size": conc + 10,
    "log_level": "WARNING",
}
DBOS(config=config)
ds = None


def account(i, s):
    return (i * 2654435761 + s) % ACCOUNTS


@DBOS.step()
async def plain_step(v: int) -> int:
    return v + 1


async def tx_body(acct: int) -> int:
    r = await ds.sql_session().execute(
        sa.text("UPDATE accounts SET balance = balance + 1 WHERE id = :id RETURNING balance"), {"id": acct}
    )
    return int(r.scalar_one())


tx_step = None


@DBOS.workflow()
async def wf(i: int, n: int) -> int:
    v = i
    for s in range(n):
        if mode == "tx":
            v = await tx_step(account(i, s))
        else:
            v = await plain_step(v)
    return v


async def main():
    global ds, tx_step
    ds = await AsyncSQLAlchemyDatasource.create(
        PG + "dbos_app", engine_kwargs={"pool_size": conc + 10, "max_overflow": 0}
    )
    tx_step = ds.transaction(isolation_level="READ COMMITTED")(tx_body)
    async with ds.engine.begin() as c:
        await c.execute(sa.text("CREATE TABLE IF NOT EXISTS accounts (id INT PRIMARY KEY, balance BIGINT NOT NULL)"))
        await c.execute(sa.text(f"INSERT INTO accounts SELECT g, 0 FROM generate_series(0, {ACCOUNTS - 1}) g ON CONFLICT DO NOTHING"))
    DBOS.launch()
    t0 = time.perf_counter()
    warm_end, end = t0 + warmup, t0 + warmup + secs
    lat = []

    async def client(c):
        k = 0
        while True:
            t = time.perf_counter()
            if t >= end:
                return
            await wf(c * 10**9 + k, nsteps)
            k += 1
            done = time.perf_counter()
            if t >= warm_end and done <= end:
                lat.append((done - t) * 1e6)

    await asyncio.gather(*(client(c) for c in range(conc)))
    lat.sort()
    p = lambda q: round(lat[int((len(lat) - 1) * q)]) if lat else 0
    print(json.dumps({"system": "dbos", "journal": "dbos-3.7.0", "steps": mode, "nsteps": nsteps, "conc": conc,
                      "secs": secs, "workflows": len(lat), "wf_per_s": round(len(lat) / secs, 1),
                      "p50_us": p(0.5), "p90_us": p(0.9), "p99_us": p(0.99)}), flush=True)
    DBOS.destroy()


asyncio.run(main())

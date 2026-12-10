/* A small SQLite workload, to compare the amalgamation built at different
 * optimisation levels: inserts in a transaction, point reads by primary key
 * and by a unique index, a scan with GROUP BY, updates. Prints CPU seconds (the machine is shared).
 * Build: gcc -O2 sqlite-speed.c sqlite3-<level>.o -lpthread -ldl -lm */
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include "sqlite3.h"

static double now(void) {
    struct timespec t;
    clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &t);
    return t.tv_sec + t.tv_nsec / 1e9;
}

static void ok(int rc, sqlite3 *db) {
    if (rc != SQLITE_OK && rc != SQLITE_DONE && rc != SQLITE_ROW) {
        fprintf(stderr, "sqlite: %s\n", sqlite3_errmsg(db));
        exit(1);
    }
}

int main(void) {
    const int n = 200000;
    sqlite3 *db;
    sqlite3_stmt *st;
    char name[64], email[64];
    ok(sqlite3_open(":memory:", &db), db);
    ok(sqlite3_exec(db, "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL,"
                        " email TEXT NOT NULL UNIQUE, n INTEGER NOT NULL)", 0, 0, 0), db);
    double t0 = now();
    ok(sqlite3_exec(db, "BEGIN", 0, 0, 0), db);
    ok(sqlite3_prepare_v2(db, "INSERT INTO users (name, email, n) VALUES (?, ?, ?)", -1, &st, 0), db);
    for (int i = 0; i < n; i++) {
        snprintf(name, sizeof name, "user %d", i);
        snprintf(email, sizeof email, "user%d@example.com", (i * 7919) % n);
        sqlite3_bind_text(st, 1, name, -1, SQLITE_TRANSIENT);
        sqlite3_bind_text(st, 2, email, -1, SQLITE_TRANSIENT);
        sqlite3_bind_int(st, 3, i % 100);
        ok(sqlite3_step(st), db);
        sqlite3_reset(st);
    }
    sqlite3_finalize(st);
    ok(sqlite3_exec(db, "COMMIT", 0, 0, 0), db);
    double t1 = now();
    long sum = 0;
    ok(sqlite3_prepare_v2(db, "SELECT name, n FROM users WHERE id = ?", -1, &st, 0), db);
    for (int i = 0; i < n; i++) {
        sqlite3_bind_int(st, 1, 1 + (i * 31) % n);
        ok(sqlite3_step(st), db);
        sum += sqlite3_column_int(st, 1);
        sqlite3_reset(st);
    }
    sqlite3_finalize(st);
    double t2 = now();
    ok(sqlite3_prepare_v2(db, "SELECT id FROM users WHERE email = ?", -1, &st, 0), db);
    for (int i = 0; i < n / 2; i++) {
        snprintf(email, sizeof email, "user%d@example.com", (i * 13) % n);
        sqlite3_bind_text(st, 1, email, -1, SQLITE_TRANSIENT);
        ok(sqlite3_step(st), db);
        sum += sqlite3_column_int(st, 0);
        sqlite3_reset(st);
    }
    sqlite3_finalize(st);
    double t3 = now();
    for (int r = 0; r < 20; r++) {
        ok(sqlite3_prepare_v2(db, "SELECT n, count(*), max(name) FROM users GROUP BY n", -1, &st, 0), db);
        while (sqlite3_step(st) == SQLITE_ROW) sum += sqlite3_column_int(st, 1);
        sqlite3_finalize(st);
    }
    double t4 = now();
    ok(sqlite3_exec(db, "BEGIN", 0, 0, 0), db);
    ok(sqlite3_prepare_v2(db, "UPDATE users SET n = n + 1, name = ? WHERE id = ?", -1, &st, 0), db);
    for (int i = 0; i < n / 2; i++) {
        snprintf(name, sizeof name, "renamed %d", i);
        sqlite3_bind_text(st, 1, name, -1, SQLITE_TRANSIENT);
        sqlite3_bind_int(st, 2, 1 + (i * 17) % n);
        ok(sqlite3_step(st), db);
        sqlite3_reset(st);
    }
    sqlite3_finalize(st);
    ok(sqlite3_exec(db, "COMMIT", 0, 0, 0), db);
    double t5 = now();
    printf("insert %.3f pk %.3f unique %.3f groupby %.3f update %.3f total %.3f (%ld)\n",
           t1 - t0, t2 - t1, t3 - t2, t4 - t3, t5 - t4, t5 - t0, sum);
    sqlite3_close(db);
    return 0;
}

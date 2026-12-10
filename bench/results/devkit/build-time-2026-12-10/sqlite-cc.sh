#!/usr/bin/env bash
# How long gcc takes on SQLite's amalgamation (libsqlite3-sys 0.40, `bundled`)
# at each optimisation level, with the flags its build script passes.
#   sqlite-cc.sh <rounds> <levels...>     e.g. sqlite-cc.sh 3 -O0 -O1 -O2 -O3 -Os
# Prints: level,seconds,load1
set -euo pipefail
rounds=$1
shift
src=$(ls -d ~/.cargo/registry/src/*/libsqlite3-sys-0.40.0/sqlite3 | head -1)/sqlite3.c
flags=(-ffunction-sections -fdata-sections -fPIC -m64
    -DSQLITE_CORE -DSQLITE_DEFAULT_FOREIGN_KEYS=1 -DSQLITE_ENABLE_API_ARMOR
    -DSQLITE_ENABLE_COLUMN_METADATA -DSQLITE_ENABLE_DBSTAT_VTAB -DSQLITE_ENABLE_FTS3
    -DSQLITE_ENABLE_FTS3_PARENTHESIS -DSQLITE_ENABLE_FTS5 -DSQLITE_ENABLE_JSON1
    -DSQLITE_ENABLE_LOAD_EXTENSION=1 -DSQLITE_ENABLE_RTREE -DSQLITE_ENABLE_STAT4
    -DSQLITE_SOUNDEX -DSQLITE_THREADSAFE=1 -DSQLITE_USE_URI -DHAVE_USLEEP=1 -DHAVE_ISNAN
    -D_POSIX_THREAD_SAFE_FUNCTIONS -DHAVE_LOCALTIME_R)
out=$(mktemp -d)
for _ in $(seq "$rounds"); do
    for level in "$@"; do
        l=$(cut -d' ' -f1 /proc/loadavg)
        s=$(date +%s.%N)
        ${CC:-gcc} "$level" "${flags[@]}" -c "$src" -o "$out/sqlite3$level.o"
        e=$(date +%s.%N)
        echo "${CC:-gcc}$level,$(echo "$e - $s" | bc),$l"
    done
done
ls -l "$out" >&2

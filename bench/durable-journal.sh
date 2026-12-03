#!/usr/bin/env bash
# giong-durable's file journal against its SQLite journal: 5-step workflows
# with plain steps (`v + 1`, so the journal is the whole cost), `conc` tasks
# on one giong worker, each journal on its own fresh file. See
# durable-journal/src/main.rs.
#
#   bench/durable-journal.sh
#
# Method
#   * For each round (ROUNDS, default 3), each concurrency (1, 8, 64) and each
#     journal, alternated: SECS (default 5) seconds measured after 1 second
#     of warm-up, in a fresh directory under DIR (default a temporary one on
#     the disk this script is on).
#   * raw.tsv: one line per run: workflows/s, p50 and p99 workflow latency
#     (µs), commits (fsyncs) per workflow, CPU per workflow (µs, the whole
#     process: the worker and, for SQLite, giong's blocking threads).
#   * medians.tsv: the median of the rounds, per journal and concurrency.
#
# Requires: cargo, awk, sort. Results: bench/results/durable-journal/.
set -euo pipefail
cd "$(dirname "$0")"

OUT=${OUT:-results/durable-journal}
ROUNDS=${ROUNDS:-3}
SECS=${SECS:-5}
BASE=${DIR:-$(pwd)}
mkdir -p "$OUT"

echo "building..." >&2
(cd durable-journal && cargo build --release -q)
BIN=durable-journal/target/release/durable-journal-bench

{
  echo "date: $(date -u +%Y-%m-%dT%H:%MZ)"
  echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')"
  echo "cores: $(nproc)"
  echo "kernel: $(uname -r)"
  echo "filesystem: $(df -T "$BASE" | awk 'NR == 2 { print $2 " on " $1 }')"
  echo "rustc: $(rustc --version)"
  echo "rounds: $ROUNDS, seconds per run: $SECS"
  echo "commit: $(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
} > "$OUT/machine.txt"

printf 'round\tjournal\tconc\tworkflows_per_s\tp50_us\tp99_us\tcommits_per_workflow\tcpu_us_per_workflow\n' > "$OUT/raw.tsv"
for round in $(seq "$ROUNDS"); do
  for conc in 1 8 64; do
    for journal in file sqlite; do
      echo "round $round, conc $conc, $journal..." >&2
      dir=$(mktemp -d "$BASE/durable-journal-run.XXXXXX")
      "$BIN" "$journal" "$dir" "$conc" "$SECS" | awk -v r="$round" '{ print r "\t" $0 }' >> "$OUT/raw.tsv"
      rm -rf "$dir"
    done
  done
done

# Medians of the rounds (the middle value of each column on its own).
awk -F'\t' -v OFS='\t' 'NR > 1 { k = $2 OFS $3; n[k]++; for (c = 4; c <= 8; c++) v[k, c, n[k]] = $c; keys[k] = 1 }
  END {
    print "journal", "conc", "workflows_per_s", "p50_us", "p99_us", "commits_per_workflow", "cpu_us_per_workflow"
    for (k in keys) {
      line = k
      for (c = 4; c <= 8; c++) {
        m = n[k]; for (i = 1; i <= m; i++) a[i] = v[k, c, i]
        for (i = 1; i <= m; i++) for (j = i + 1; j <= m; j++) if (a[j] + 0 < a[i] + 0) { t = a[i]; a[i] = a[j]; a[j] = t }
        line = line OFS a[int((m + 1) / 2)]
      }
      print line
    }
  }' "$OUT/raw.tsv" | { read -r head; echo "$head"; sort -t$'\t' -k2,2n -k1,1; } > "$OUT/medians.tsv"
cat "$OUT/medians.tsv"

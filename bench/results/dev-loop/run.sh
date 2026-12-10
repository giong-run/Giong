#!/usr/bin/env bash
# The runs of README.md.
# usage: [STEPS="fresh env load loadfresh"] run.sh PROJECT PORT OUT_DIR GIONG...
#
# PROJECT is a project from `giong new api --no-git`, built once, whose
# default address and .env.example's LISTEN were set to 127.0.0.1:PORT. The
# giong binaries are compared in the order given, interleaved. STEPS picks the
# runs (default: fresh env load).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
project=$1 port=$2 out=$3
shift 3
mkdir -p "$out"
steps=" ${STEPS:-fresh env load} "

load() { # NAME BINARY FILE: 10 saves under 16 looping clients
  (cd "$project" && "$2" dev --background >/dev/null)
  sleep 1
  { uptime; python3 "$here/load.py" "$project" "$port" 10 16; uptime; } | sed "s/^/$1 /" >> "$out/$3"
  (cd "$project" && "$2" dev stop >/dev/null)
  sleep 1
}

# 1. A project fresh from giong new: no .env.
if [[ $steps == *" fresh "* ]]; then
  rm -f "$project/.env"
  { uptime; python3 "$here/devloop.py" "$project" "$port" 7 3 "$@"; uptime; } > "$out/fresh-project.out" 2>&1
fi

# 2. LISTEN in .env: giong dev hands the socket down with every build.
if [[ $steps == *" env "* ]]; then
  echo "LISTEN=127.0.0.1:$port" > "$project/.env"
  { uptime; python3 "$here/devloop.py" "$project" "$port" 7 3 "$@"; uptime; } > "$out/listen-in-env.out" 2>&1
fi

# 3. The same under load, two runs of 10 saves per binary, interleaved.
if [[ $steps == *" load "* ]]; then
  echo "LISTEN=127.0.0.1:$port" > "$project/.env"
  : > "$out/load-listen-in-env.out"
  for round in 1 2; do
    for b in "$@"; do load "$(basename "$b")" "$b" load-listen-in-env.out; done
  done
fi

# 4. Under load without .env (a fresh project).
if [[ $steps == *" loadfresh "* ]]; then
  rm -f "$project/.env"
  : > "$out/load-fresh-project.out"
  for round in 1 2; do
    for b in "$@"; do load "$(basename "$b")" "$b" load-fresh-project.out; done
  done
fi
rm -f "$project/.env"

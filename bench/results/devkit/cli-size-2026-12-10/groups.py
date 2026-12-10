#!/usr/bin/env python3
"""Groups the functions of `cargo bloat --release -p giong-cli -n 0
--message-format json` by module (giong's commands, std's sorts, std's
backtrace symbolizer, formatting) and prints the largest groups in bytes.

    groups.py bloat.json
"""
import collections, json, re, sys

d = json.load(open(sys.argv[1]))
g = collections.Counter()
for f in d["functions"]:
    n, s = f["name"], f["size"]
    if re.search(r"gimli|addr2line|backtrace|miniz_oxide|rustc_demangle|symbolize|object::read", n):
        k = "std: backtrace symbolizer (gimli, addr2line, miniz_oxide)"
    elif "core::slice::sort" in n:
        k = "std: slice sorts (one copy per element type and comparison)"
    elif re.search(r"core::fmt|alloc::fmt|Formatter|Display>::fmt|Debug>::fmt", n):
        k = "std: formatting"
    elif re.match(r"<?giong::cmd::(\w+)", n):
        k = "giong::cmd::" + re.match(r"<?giong::cmd::(\w+)", n).group(1)
    elif re.match(r"<?giong::(\w+)", n):
        k = "giong::" + re.match(r"<?giong::(\w+)", n).group(1)
    elif "giong_json" in n:
        k = "giong_json"
    else:
        k = "std/core/alloc: other (" + f.get("crate", "?") + ")"
    g[k] += s
print(f"text section {d['text-section-size']} B, file {d['file-size']} B (bloat builds with symbols)")
for k, v in g.most_common(40):
    print(f"{v:9d}  {k}")

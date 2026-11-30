import re,statistics,collections,sys
d=collections.defaultdict(list)
for f in sys.argv[1:]:
  for l in open(f):
    m=re.match(r'(\S+)\s+p50 (\S+) p99 (\S+) p99.9 (\S+)',l)
    if m: d[m[1]].append((float(m[2]),float(m[3]),float(m[4])))
for k,v in d.items(): print('%-16s n %d median p50 %.3f p99 %.3f p99.9 %.3f | p99s %s'%((k,len(v))+tuple(statistics.median(x[i] for x in v) for i in range(3))+(' '.join('%.2f'%x[1] for x in v),)))

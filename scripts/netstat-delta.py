import time,sys
def snap():
    d={}
    for f in ("/proc/net/netstat","/proc/net/snmp"):
        lines=open(f).read().splitlines()
        for i in range(0,len(lines),2):
            k=lines[i].split(); v=lines[i+1].split()
            for a,b in zip(k[1:],v[1:]):
                try: d[k[0]+a]=int(b)
                except: pass
    return d
prev=snap()
while True:
    time.sleep(10)
    cur=snap()
    out=[f"{k}={cur[k]-prev.get(k,0)}" for k in sorted(cur) if cur[k]!=prev.get(k,0) and any(s in k for s in ("Rst","Reset","Abort","Challenge","TW","PAWS","Overflow","Drop","Refused","AttemptFails","Cookie","Retrans","Prune","Collapse"))]
    print(time.strftime("%H:%M:%S",time.gmtime()), " ".join(out), flush=True)
    prev=cur

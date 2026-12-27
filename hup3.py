import os,signal,time,sys
if os.fork(): os.wait(); sys.exit()
os.setsid()
log=lambda *a: os.write(1,(" ".join(map(str,a))+"\n").encode())
def watch(name):
    for s in (signal.SIGHUP,signal.SIGCONT): signal.signal(s,lambda n,f: log(name,"got",signal.Signals(n).name))
watch("leader")
m=os.fork()
if m==0:
    watch("member"); 
    for _ in range(4): time.sleep(.5)
    os._exit(0)
s=os.fork()
if s==0:
    signal.signal(signal.SIGHUP,signal.SIG_DFL); time.sleep(60); os._exit(0)
time.sleep(.1); os.kill(s,signal.SIGSTOP)
k=os.fork()
if k==0:
    c=os.fork()
    if c==0: time.sleep(.3); os._exit(0)
    os.setpgid(0,0); os.waitpid(c,0); time.sleep(.2); os._exit(0)
os.waitpid(k,0); print(os.waitpid(s,os.WNOHANG)); os.waitpid(m,0)

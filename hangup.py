import subprocess, sys, os, tempfile, shutil, signal, time
giong, sandbox = sys.argv[1], sys.argv[2]
d=tempfile.mkdtemp(prefix="hup-", dir=None)
os.makedirs(d+"/src"); open(d+"/Cargo.toml","w").write('[package]\nname="hup"\nversion="0.1.0"\nedition="2021"\n[workspace]\n'); open(d+"/src/main.rs","w").write("fn main() {}\n")
lead='''
import subprocess,sys,signal,os,time
def got(n,f): print("leader got",signal.Signals(n).name,round(time.time()-t0,2),flush=True)
t0=time.time()
for s in (signal.SIGHUP,signal.SIGCONT): signal.signal(s,got)
z=subprocess.Popen(["sleep","300"]); os.kill(z.pid,signal.SIGSTOP)
r=subprocess.run([sys.argv[1],"check","--no-clippy",sys.argv[2]],stdout=subprocess.DEVNULL)
print("giong",r.returncode,round(time.time()-t0,2),"sleep",z.poll(),flush=True)
z.kill()
'''
p=subprocess.Popen([sys.executable,"-c",lead,giong,sandbox],cwd=d,start_new_session=True)
p.wait(100); print(sandbox,"status",p.returncode); shutil.rmtree(d)

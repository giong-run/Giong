//! Scratch diagnostic, never to be merged: does stopping and killing a tree
//! inside one's own process group get that group SIGHUP on this machine?
#![cfg(unix)]

use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

/// `$1`: old (stop, then kill, the tree in this shell's group) or new (the
/// tree in a group of its own, killed by group). `$2`: rounds. Counts the
/// SIGHUPs this shell got.
const VICTIM: &str = r#"
hups=0
trap 'hups=$((hups+1))' HUP
mode=$1; rounds=$2
i=0
while [ $i -lt $rounds ]; do
  i=$((i+1))
  if [ "$mode" = old ]; then
    sh -c "sh -c 'sleep 600 & sleep 600 & wait' & sleep 600 & wait" &
  else
    perl -e 'setpgrp(0,0); exec @ARGV' sh -c "sh -c 'sleep 600 & sleep 600 & wait' & sleep 600 & wait" &
  fi
  root=$!
  n=0
  while :; do
    all=$(ps -A -o pid= -o ppid= | awk -v r=$root 'BEGIN{s[r]=1} {p[$1]=$2} END{c=1; while(c){c=0; for(k in p) if(!(k in s) && (p[k] in s)){s[k]=1;c=1}} for(k in s) if(k!=r) printf "%s ", k}')
    set -- $all
    [ $# -ge 4 ] && break
    n=$((n+1)); [ $n -gt 100 ] && break
    sleep 0.05
  done
  if [ "$mode" = old ]; then
    /bin/kill -STOP $root
    /bin/kill -STOP $all
    /bin/kill -KILL $root $all
  else
    /bin/kill -KILL -- -$root
  fi
  wait $root 2>/dev/null
done
echo "mode=$mode rounds=$rounds hups=$hups pid=$$ pgid=$(ps -o pgid= -p $$ | tr -d ' ') tty=$(ps -o tty= -p $$ | tr -d ' ')"
"#;

fn sh(script: &str, args: &[&str], own_group: bool) -> String {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(script).arg("sh").args(args);
    cmd.stdin(Stdio::null()).stderr(Stdio::piped());
    if own_group {
        cmd.process_group(0);
    }
    match cmd.output() {
        Ok(o) => format!(
            "{}{} [{}]",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr),
            o.status
        ),
        Err(e) => format!("spawn failed: {e}"),
    }
}

#[test]
fn diagnostic() {
    let me = std::process::id();
    let mut out = String::new();
    out += &format!("uname: {}\n", sh("uname -a", &[], false).trim());
    out += &format!(
        "sessions (python getsid): {}\n",
        sh(
            "python3 -c 'import os,sys\nfor p in (1, os.getpid(), os.getppid()):\n    try: print(p, os.getsid(p), os.getpgid(p))\n    except Exception as e: print(p, repr(e))'",
            &[],
            false
        )
        .trim()
    );
    out += &format!(
        "ps: {}\n",
        sh(
            &format!("ps -o pid,ppid,pgid,sess,tty,command -p 1,{me},$$ 2>&1 | cut -c1-120"),
            &[],
            false
        )
    );
    // The victim leads a group, its parent (this process) is in another
    // group of the same session: what a CI step, an agent's shell or a
    // terminal's job control make of `giong dev`.
    out += &format!(
        "old, own group: {}\n",
        sh(VICTIM, &["old", "60"], true).trim()
    );
    out += &format!(
        "new, own group: {}\n",
        sh(VICTIM, &["new", "60"], true).trim()
    );
    // The same under a terminal of its own (a session apart from launchd's).
    std::fs::write("/tmp/hupdiag-victim.sh", VICTIM).unwrap();
    out += &format!(
        "old, in a pty: {}\n",
        sh(
            "script -q /dev/null sh -c 'perl -e \"setpgrp(0,0); exec @ARGV\" sh /tmp/hupdiag-victim.sh old 30; echo script-done' 2>&1 | tr -d '\\r'",
            &[],
            false
        )
        .trim()
    );
    panic!("DIAGNOSTIC RESULT (this test always fails, to show it):\n{out}");
}

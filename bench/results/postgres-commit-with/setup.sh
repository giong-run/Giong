W=/tmp/pgx; B=/usr/lib/postgresql/16/bin; cd /home/user/txb
cp slowsync.so $W/; truncate -s 4096 $W/delay; chmod 755 $W $W/slowsync.so; chmod 644 $W/delay; chown postgres $W
asp() { setpriv --reuid=postgres --regid=postgres --clear-groups "$@"; }
[ -d $W/data ] || asp $B/initdb -D $W/data -U postgres -A trust -E UTF8 --locale=C >/dev/null
printf "listen_addresses='127.0.0.1'\nport=24571\nunix_socket_directories='$W'\nshared_buffers=512MB\nmax_connections=100\nmax_wal_size=8GB\ncheckpoint_timeout=1h\nautovacuum=off\nfsync=on\n" > $W/data/postgresql.auto.conf
LD_PRELOAD=$W/slowsync.so SLOWSYNC_FILE=$W/delay setsid taskset -c 0-1 setpriv --reuid=postgres --regid=postgres --clear-groups $B/postgres -D $W/data >$W/server.log 2>&1 </dev/null &
for i in $(seq 100); do $B/pg_isready -q -h 127.0.0.1 -p 24571 && break; sleep 0.1; done
python3 -I -c "import struct;f=open('$W/delay','r+b');f.write(struct.pack('<I',1000))"
psql -X -q -h 127.0.0.1 -p 24571 -U postgres <<'S'
drop table if exists issues, activity, invitations, notices;
create table issues(id bigint primary key, status text not null, updated_at timestamptz default now()) with (fillfactor=60);
insert into issues select g,'open' from generate_series(1,40000) g;
create table activity(id bigserial primary key, issue_id bigint, user_id bigint, old text, new text, at timestamptz default now());
create table invitations(id bigserial primary key, team_id bigint, email text, at timestamptz default now());
create table notices(id bigserial primary key, user_id bigint, what text, at timestamptz default now());
vacuum analyze;
S
for ow in 250 500; do taskset -c 2 ./delayproxy $((24571+ow)) 24571 $ow >/dev/null 2>&1 & echo $! >> $W/proxies; done; sleep 0.3

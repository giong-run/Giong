// macOS facts the kqueue driver may stand on, and what its calls cost.
// cc -O2 -o probe probe.c && ./probe
#ifndef SO_NUMRCVPKT
#define SO_NUMRCVPKT 0x1112 /* sys/socket_private.h: datagrams waiting */
#endif
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/event.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

static uint64_t now(void) { return clock_gettime_nsec_np(CLOCK_UPTIME_RAW); }
static int nb(int fd) { int on = 1; return ioctl(fd, FIONBIO, &on); }
static struct timespec zero = {0, 0};

static int listener(struct sockaddr_in *a, int nonblock, int nodelay) {
    int l = socket(AF_INET, SOCK_STREAM, 0), one = 1;
    memset(a, 0, sizeof *a);
    a->sin_family = AF_INET; a->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (bind(l, (void *)a, sizeof *a)) perror("bind");
    socklen_t n = sizeof *a; getsockname(l, (void *)a, &n);
    if (nodelay) setsockopt(l, IPPROTO_TCP, TCP_NODELAY, &one, 4);
    setsockopt(l, SOL_SOCKET, SO_NOSIGPIPE, &one, 4);
    if (nonblock) nb(l);
    fcntl(l, F_SETFD, FD_CLOEXEC);
    listen(l, 128);
    return l;
}
static int dial(struct sockaddr_in *a) {
    int c = socket(AF_INET, SOCK_STREAM, 0), one = 1;
    if (connect(c, (void *)a, sizeof *a)) perror("connect");
    setsockopt(c, IPPROTO_TCP, TCP_NODELAY, &one, 4);
    return c;
}
static void pair(int *s, int *c) {
    struct sockaddr_in a; int l = listener(&a, 0, 1);
    *c = dial(&a); *s = accept(l, 0, 0); nb(*s); nb(*c); close(l);
}
static int reg(int kq, int fd, int filter, int flags) {
    struct kevent e; EV_SET(&e, fd, filter, flags, 0, 0, 0);
    return kevent(kq, &e, 1, 0, 0, 0);
}
static void show(int kq, const char *what, int ms) {
    struct kevent e[8]; struct timespec t = {ms / 1000, (ms % 1000) * 1000000L};
    int n = kevent(kq, 0, 0, e, 8, &t);
    printf("  %-46s %d event(s)", what, n);
    for (int i = 0; i < n; i++)
        printf(" [%s data=%ld fflags=%#x%s%s%s]", e[i].filter == EVFILT_READ ? "READ" : e[i].filter == EVFILT_WRITE ? "WRITE" : e[i].filter == EVFILT_EXCEPT ? "EXCEPT" : "?",
               (long)e[i].data, e[i].fflags, e[i].flags & EV_EOF ? " EOF" : "", e[i].flags & EV_ERROR ? " ERROR" : "", e[i].flags & EV_OOBAND ? " OOBAND" : "");
    printf("\n");
}
#define COST(name, n, ...) do { uint64_t best = ~0ull; for (int r = 0; r < 7; r++) { uint64_t t = now(); for (int i = 0; i < n; i++) { __VA_ARGS__; } t = now() - t; if (t < best) best = t; } printf("  %-46s %7.0f ns\n", name, (double)best / n); } while (0)

static void inherit(void) {
    printf("what an accepted socket has from its listener\n");
    for (int on = 0; on < 2; on++) {
        struct sockaddr_in a; int l = listener(&a, on, on);
        int c = dial(&a); if (on) usleep(20000);
        int s = accept(l, 0, 0), v = 0; socklen_t n = 4;
        getsockopt(s, IPPROTO_TCP, TCP_NODELAY, &v, &n); int nd = v; v = 0; n = 4;
        getsockopt(s, SOL_SOCKET, SO_NOSIGPIPE, &v, &n);
        printf("  listener nonblock=%d nodelay=%d: accepted nonblock=%d nodelay=%d nosigpipe=%d cloexec=%d\n", on, on,
               !!(fcntl(s, F_GETFL) & O_NONBLOCK), !!nd, !!v, fcntl(s, F_GETFD));
        close(s); close(c); close(l);
    }
}
static void read_semantics(void) {
    char b[4096]; int s, c, kq = kqueue();
    printf("read events (EV_CLEAR)\n");
    pair(&s, &c); reg(kq, s, EVFILT_READ, EV_ADD | EV_CLEAR);
    show(kq, "nothing sent", 20);
    write(c, b, 100); show(kq, "100 bytes sent", 100); show(kq, "again without a read", 20);
    printf("  recv(50) = %zd\n", recv(s, b, 50, 0)); show(kq, "after reading 50 of 100", 20);
    write(c, b, 10); show(kq, "10 more sent (60 there)", 100);
    printf("  recv = %zd\n", recv(s, b, 4096, 0)); show(kq, "after a short read that emptied it", 20);
    write(c, b, 7); usleep(5000); printf("  recv before the wait = %zd\n", recv(s, b, 4096, 0));
    show(kq, "wait after the data was taken already", 20);
    write(c, b, 5); shutdown(c, SHUT_WR); show(kq, "5 bytes and FIN", 100);
    printf("  recv = %zd\n", recv(s, b, 4096, 0)); show(kq, "after a short read, FIN came before it", 20);
    printf("  recv = %zd\n", recv(s, b, 4096, 0)); close(s); close(c);

    pair(&s, &c); reg(kq, s, EVFILT_READ, EV_ADD | EV_CLEAR);
    write(c, b, 5); show(kq, "5 bytes", 100); printf("  recv = %zd\n", recv(s, b, 4096, 0));
    shutdown(c, SHUT_WR); show(kq, "FIN alone after the read", 100); close(s); close(c);

    pair(&s, &c); reg(kq, s, EVFILT_READ, EV_ADD | EV_CLEAR);
    write(c, b, 5); send(c, "!", 1, MSG_OOB); write(c, b, 9); usleep(5000);
    show(kq, "5 bytes, urgent byte, 9 bytes", 100);
    printf("  recv = %zd", recv(s, b, 4096, 0)); printf(" then %zd", recv(s, b, 4096, 0)); printf(" then %zd\n", recv(s, b, 4096, 0));
    show(kq, "after", 20); close(s); close(c);

    pair(&s, &c); reg(kq, s, EVFILT_READ, EV_ADD | EV_CLEAR);
    write(c, b, 5); show(kq, "5 bytes", 100); send(c, "!", 1, MSG_OOB); usleep(2000); write(c, b, 9); usleep(5000);
    printf("  recv after 5+urgent+9, event not taken = %zd\n", recv(s, b, 4096, 0));
    show(kq, "the event then", 20); printf("  recv = %zd\n", recv(s, b, 4096, 0)); close(s); close(c);

    pair(&s, &c); reg(kq, s, EVFILT_READ, EV_ADD | EV_CLEAR);
    write(c, b, 5); usleep(2000); struct linger lg = {1, 0}; setsockopt(c, SOL_SOCKET, SO_LINGER, &lg, sizeof lg); close(c); usleep(2000);
    show(kq, "5 bytes then RST", 100); ssize_t r = recv(s, b, 4096, 0); printf("  recv = %zd errno %d", r, r < 0 ? errno : 0);
    r = recv(s, b, 4096, 0); printf(" then %zd errno %d\n", r, r < 0 ? errno : 0); close(s);

    int sp[2]; socketpair(AF_UNIX, SOCK_STREAM, 0, sp); nb(sp[0]); nb(sp[1]); reg(kq, sp[0], EVFILT_READ, EV_ADD | EV_CLEAR);
    write(sp[1], b, 100); show(kq, "unix: 100 bytes", 100); printf("  recv = %zd\n", recv(sp[0], b, 4096, 0));
    write(sp[1], b, 5); shutdown(sp[1], SHUT_WR); show(kq, "unix: 5 bytes and end", 100); close(sp[0]); close(sp[1]);

    struct sockaddr_in a; int l = listener(&a, 1, 1); reg(kq, l, EVFILT_READ, EV_ADD | EV_CLEAR);
    int d[3]; for (int i = 0; i < 3; i++) d[i] = dial(&a); usleep(20000);
    show(kq, "listener: 3 connections", 100); int x = accept(l, 0, 0); show(kq, "after one accept", 20);
    int e = dial(&a); show(kq, "one more connection", 100);
    int kq2 = kqueue(), l2 = dup(l); reg(kq2, l2, EVFILT_READ, EV_ADD | EV_CLEAR); show(kq2, "a dup of it on a second queue", 100);
    int f = dial(&a); show(kq, "one more: first queue", 100); show(kq2, "one more: second queue", 100);
    for (int i = 0; i < 3; i++) close(d[i]); close(x); close(e); close(f); close(l); close(l2); close(kq); close(kq2);
}
static void write_events(void) {
    printf("events of the server side over 20000 echo round trips of 64 bytes\n");
    for (int both = 0; both < 2; both++) for (int spin = 0; spin < 2; spin++) {
        int s, c, kq = kqueue(); pair(&s, &c); int fl = fcntl(c, F_GETFL); fcntl(c, F_SETFL, fl & ~O_NONBLOCK);
        reg(kq, s, EVFILT_READ, EV_ADD | EV_CLEAR); if (both) reg(kq, s, EVFILT_WRITE, EV_ADD | EV_CLEAR);
        pthread_t t; int cc = c;
        extern void *client(void *); pthread_create(&t, 0, client, &cc);
        char b[4096]; long waits = 0, reads = 0, writes = 0, alone = 0; struct kevent e[8];
        uint64_t t0 = now(); struct timespec z = {0, 0};
        for (int done = 0; !done;) {
            int n = kevent(kq, 0, 0, e, 8, spin ? &z : 0); if (n <= 0) continue;
            waits++; int rd = 0;
            for (int i = 0; i < n; i++) if (e[i].filter == EVFILT_READ) { rd = 1; reads++; } else writes++;
            if (!rd) { alone++; continue; }
            ssize_t r = recv(s, b, sizeof b, MSG_DONTWAIT); if (r == 0) done = 1; if (r > 0) send(s, b, r, 0);
        }
        uint64_t dt = now() - t0; pthread_join(t, 0);
        printf("  %-14s %-8s %5.0f ns/trip, waits %ld, read events %ld, write events %ld, waits for a write event alone %ld\n", both ? "read+write" : "read only", spin ? "spinning" : "blocking", dt / 20000.0, waits, reads, writes, alone);
        close(s); close(c); close(kq);
    }
}
void *client(void *p) {
    int c = *(int *)p; char b[4096] = {0};
    for (int i = 0; i < 20000; i++) { write(c, b, 64); if (read(c, b, sizeof b) <= 0) break; }
    shutdown(c, SHUT_WR); return 0;
}
static _Atomic uint64_t seen; static int wkq; static int wpipe[2];
static void *waiter(void *p) {
    struct kevent e; for (int i = 0; i < 2000; i++) { kevent(wkq, 0, 0, &e, 1, 0); atomic_store(&seen, now()); } return p;
}
static void costs(void) {
    char b[4096]; int s, c, kq = kqueue(), on = 1; struct kevent e[8]; pair(&s, &c); reg(kq, s, EVFILT_READ, EV_ADD | EV_CLEAR);
    printf("cost of a call\n");
    COST("getppid", 100000, getppid());
    COST("clock_gettime_nsec_np(UPTIME_RAW)", 100000, now());
    COST("recv that finds nothing (EAGAIN)", 100000, recv(s, b, 4096, MSG_DONTWAIT));
    COST("kevent, no events, zero timeout", 100000, kevent(kq, 0, 0, e, 8, &zero));
    { struct kevent64_s e6[8];
      COST("kevent64, no events, zero timeout", 20000, kevent64(kq, 0, 0, e6, 8, 0, &zero));
      COST("kevent64, no events, KEVENT_FLAG_IMMEDIATE", 100000, kevent64(kq, 0, 0, e6, 8, KEVENT_FLAG_IMMEDIATE, 0));
      COST("send 64 + kevent, zero timeout + recv 64", 20000, { send(c, b, 64, 0); kevent(kq, 0, 0, e, 8, &zero); recv(s, b, 4096, MSG_DONTWAIT); });
      COST("send 64 + kevent64 immediate + recv 64", 20000, { send(c, b, 64, 0); kevent64(kq, 0, 0, e6, 8, KEVENT_FLAG_IMMEDIATE, 0); recv(s, b, 4096, MSG_DONTWAIT); }); }
    COST("fcntl F_SETFD", 100000, fcntl(s, F_SETFD, FD_CLOEXEC));
    COST("fcntl F_GETFL", 100000, fcntl(s, F_GETFL));
    COST("ioctl FIONBIO", 100000, ioctl(s, FIONBIO, &on));
    COST("setsockopt TCP_NODELAY", 100000, setsockopt(s, IPPROTO_TCP, TCP_NODELAY, &on, 4));
    struct kevent ch[2], out[2];
    COST("kevent add+delete read (2 calls)", 20000, { EV_SET(&ch[0], c, EVFILT_READ, EV_ADD | EV_CLEAR | EV_RECEIPT, 0, 0, 0); kevent(kq, ch, 1, out, 1, 0); EV_SET(&ch[0], c, EVFILT_READ, EV_DELETE | EV_RECEIPT, 0, 0, 0); kevent(kq, ch, 1, out, 1, 0); });
    COST("kevent add+delete read and write (2 calls)", 20000, { EV_SET(&ch[0], c, EVFILT_READ, EV_ADD | EV_CLEAR | EV_RECEIPT, 0, 0, 0); EV_SET(&ch[1], c, EVFILT_WRITE, EV_ADD | EV_CLEAR | EV_RECEIPT, 0, 0, 0); kevent(kq, ch, 2, out, 2, 0); EV_SET(&ch[0], c, EVFILT_READ, EV_DELETE | EV_RECEIPT, 0, 0, 0); EV_SET(&ch[1], c, EVFILT_WRITE, EV_DELETE | EV_RECEIPT, 0, 0, 0); kevent(kq, ch, 2, out, 2, 0); });
    COST("send 64 + recv 64 + recv nothing", 20000, { send(c, b, 64, 0); recv(s, b, 4096, MSG_DONTWAIT); recv(s, b, 4096, MSG_DONTWAIT); });
    COST("send 64 + recv 64", 20000, { send(c, b, 64, 0); recv(s, b, 4096, MSG_DONTWAIT); });
    COST("socketpair + close", 5000, { int sp[2]; socketpair(AF_UNIX, SOCK_STREAM, 0, sp); close(sp[0]); close(sp[1]); });
    int u1 = socket(AF_INET, SOCK_DGRAM, 0), u2 = socket(AF_INET, SOCK_DGRAM, 0); struct sockaddr_in a = {0}; a.sin_family = AF_INET; a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    bind(u1, (void *)&a, sizeof a); socklen_t n = sizeof a; getsockname(u1, (void *)&a, &n); nb(u1);
    COST("udp sendto 64 + recvfrom 64", 20000, { sendto(u2, b, 64, 0, (void *)&a, sizeof a); recvfrom(u1, b, 4096, 0, 0, 0); });
    COST("udp sendto 64 + recvmsg 64 with address", 20000, { struct sockaddr_in f; struct iovec v = {b, 4096}; struct msghdr m = {&f, sizeof f, &v, 1, 0, 0, 0}; sendto(u2, b, 64, 0, (void *)&a, sizeof a); recvmsg(u1, &m, 0); });
    COST("udp recvfrom that finds nothing", 100000, recvfrom(u1, b, 4096, 0, 0, 0));
    wkq = kqueue(); EV_SET(&ch[0], 0, EVFILT_USER, EV_ADD | EV_CLEAR, 0, 0, 0); kevent(wkq, ch, 1, 0, 0, 0);
    COST("EVFILT_USER trigger, nobody waits", 100000, { EV_SET(&ch[0], 0, EVFILT_USER, 0, NOTE_TRIGGER, 0, 0); kevent(wkq, ch, 1, 0, 0, 0); });
    kevent(wkq, 0, 0, e, 8, &zero);
    for (int us = 0; us < 2; us++) {
        pthread_t t; pthread_create(&t, 0, waiter, 0); uint64_t *lat = malloc(2000 * 8), ring = 0;
        for (int i = 0; i < 2000; i++) { atomic_store(&seen, 0); uint64_t w = now(); uint64_t gap = us ? 1000000 : 50000; while (now() - w < gap) { } 
            w = now(); EV_SET(&ch[0], 0, EVFILT_USER, 0, NOTE_TRIGGER, 0, 0); kevent(wkq, ch, 1, 0, 0, 0); ring += now() - w; uint64_t x; while (!(x = atomic_load(&seen))) {} lat[i] = x - w; }
        pthread_join(t, 0); int cmp(const void *, const void *); qsort(lat, 2000, 8, cmp);
        printf("  wake a waiting thread after %4d us of sleep: p50 %llu ns p99 %llu ns, the trigger itself %llu ns\n", us ? 1000 : 50, lat[1000], lat[1980], ring / 2000); free(lat);
    }
}
/* Whether kqueue tells of what a pipe gets, anonymous or named. */
static void pipes(void) {
    char path[64]; snprintf(path, sizeof path, "/tmp/giong-probe-%d", getpid());
    printf("events of a pipe (EV_CLEAR; then without it; then added again before each look)\n");
    for (int named = 0; named < 2; named++) for (int how = 0; how < 3; how++) {
        int p[2]; char b[4096] = {0}; struct stat st; struct kevent e; struct timespec t = {0, 50000000};
        if (named) { mkfifo(path, 0600); p[0] = open(path, O_RDONLY | O_NONBLOCK); p[1] = open(path, O_WRONLY); unlink(path); } else pipe(p);
        nb(p[0]); nb(p[1]); fstat(p[0], &st);
        int kq = kqueue(), flags = EV_ADD | (how == 1 ? 0 : EV_CLEAR); reg(kq, p[0], EVFILT_READ, flags);
        printf("  %s %d: mode %o dev %d nlink %d;", named ? "named" : "anonymous", how, st.st_mode, (int)st.st_dev, (int)st.st_nlink);
#define LOOK(what) do { if (how == 2) reg(kq, p[0], EVFILT_READ, flags); int n = kevent(kq, 0, 0, &e, 1, &t); printf(" %s: %d", what, n); if (n > 0) printf(" [data=%ld%s%s]", (long)e.data, e.flags & EV_EOF ? " EOF" : "", e.flags & EV_ERROR ? " ERROR" : ""); } while (0)
        LOOK("empty"); write(p[1], b, 100); LOOK("100 written"); read(p[0], b, 4096); read(p[0], b, 4096); LOOK("read empty");
        write(p[1], b, 100); LOOK("100 more"); read(p[0], b, 50); LOOK("50 read"); write(p[1], b, 10); LOOK("10 more"); read(p[0], b, 4096);
        while (write(p[1], b, 4096) > 0) { } LOOK("full"); while (read(p[0], b, 4096) > 0) { } write(p[1], b, 100); LOOK("emptied, 100 more"); read(p[0], b, 4096);
        reg(kq, p[1], EVFILT_WRITE, EV_ADD | EV_ONESHOT); LOOK("room, one-shot write filter"); while (write(p[1], b, 4096) > 0) { }
        kevent(kq, 0, 0, &e, 1, &t); reg(kq, p[1], EVFILT_WRITE, EV_ADD | EV_CLEAR); LOOK("full, write filter"); while (read(p[0], b, 4096) > 0) { } LOOK("emptied, write filter");
        close(p[1]); LOOK("writer closed"); printf("\n"); close(p[0]); close(kq);
    }
}
/* What a read event of a datagram socket counts. */
static void datagrams(void) {
    char b[4096]; int kq = kqueue(), u1 = socket(AF_INET, SOCK_DGRAM, 0), u2 = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in a = {0}; a.sin_family = AF_INET; a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    bind(u1, (void *)&a, sizeof a); socklen_t n = sizeof a; getsockname(u1, (void *)&a, &n); nb(u1); reg(kq, u1, EVFILT_READ, EV_ADD | EV_CLEAR);
    int sizes[] = {64, 64, 10, 0, 1000}; struct kevent e; int nr, nread;
    printf("read events of a UDP socket\n");
    for (int k = 1; k <= 5; k++) {
        for (int i = 0; i < k; i++) sendto(u2, b, sizes[i], 0, (void *)&a, sizeof a);
        usleep(1000); int ev = kevent(kq, 0, 0, &e, 1, &zero); ioctl(u1, FIONREAD, &nread);
        nr = 0; socklen_t l = 4; int r = getsockopt(u1, SOL_SOCKET, SO_NREAD, &nr, &l); int np = 0; l = 4; int r2 = getsockopt(u1, SOL_SOCKET, SO_NUMRCVPKT, &np, &l);
        printf("  %d datagram(s): %d event(s) data=%ld, FIONREAD %d, SO_NREAD %d (%d), SO_NUMRCVPKT %d (%d); recv:", k, ev, ev > 0 ? (long)e.data : 0, nread, nr, r, np, r2);
        for (;;) { ssize_t g = recv(u1, b, 4096, 0); if (g < 0) break; ev = kevent(kq, 0, 0, &e, 1, &zero); printf(" %zd%s", g, ev > 0 ? "(event)" : ""); }
        printf("\n");
    }
    struct timespec t = {0, 50000000};
    printf("  an empty datagram alone:"); sendto(u2, b, 0, 0, (void *)&a, sizeof a);
    int ev = kevent(kq, 0, 0, &e, 1, &t); printf(" %d event(s) data=%ld;", ev, ev > 0 ? (long)e.data : 0); printf(" recv %zd;", recv(u1, b, 4096, 0));
    sendto(u2, b, 10, 0, (void *)&a, sizeof a); kevent(kq, 0, 0, &e, 1, &t); sendto(u2, b, 0, 0, (void *)&a, sizeof a);
    ev = kevent(kq, 0, 0, &e, 1, &t); printf(" behind one of 10 bytes: %d event(s) data=%ld\n", ev, ev > 0 ? (long)e.data : 0); while (recv(u1, b, 4096, 0) >= 0) { }
}
int cmp(const void *a, const void *b) { uint64_t x = *(uint64_t *)a, y = *(uint64_t *)b; return x < y ? -1 : x > y; }
int main(int argc, char **argv) { setvbuf(stdout, 0, _IOLBF, 0); if (argc > 1) { if (!strcmp(argv[1], "pipes")) pipes(); if (!strcmp(argv[1], "udp")) datagrams(); return 0; } inherit(); read_semantics(); write_events(); pipes(); datagrams(); costs(); return 0; }

// Counts the receive, send and epoll_wait calls of a program, at its own
// speed (strace slows a client down enough to change how many statements
// share a write). Loaded with LD_PRELOAD by run.sh; the counts go to stderr
// when the program ends.
//
//   cc -O2 -shared -fPIC -o count.so count.c
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdio.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/types.h>

static unsigned long receives, receives_empty, sends, waits;
static ssize_t (*next_recv)(int, void *, size_t, int);
static ssize_t (*next_recvfrom)(int, void *, size_t, int, struct sockaddr *, socklen_t *);
static ssize_t (*next_send)(int, const void *, size_t, int);
static ssize_t (*next_sendto)(int, const void *, size_t, int, const struct sockaddr *, socklen_t);
static ssize_t (*next_sendmsg)(int, const struct msghdr *, int);
static long (*next_syscall)(long, long, long, long, long, long, long);

__attribute__((constructor)) static void begin(void) {
    next_recv = dlsym(RTLD_NEXT, "recv");
    next_recvfrom = dlsym(RTLD_NEXT, "recvfrom");
    next_send = dlsym(RTLD_NEXT, "send");
    next_sendto = dlsym(RTLD_NEXT, "sendto");
    next_sendmsg = dlsym(RTLD_NEXT, "sendmsg");
    next_syscall = dlsym(RTLD_NEXT, "syscall");
}

__attribute__((destructor)) static void end(void) {
    fprintf(stderr, "recv=%lu recv_eagain=%lu send=%lu epoll_wait=%lu\n", receives,
            receives_empty, sends, waits);
}

static ssize_t received(ssize_t n) {
    receives++;
    if (n < 0 && errno == EAGAIN) receives_empty++;
    return n;
}

ssize_t recv(int fd, void *buf, size_t len, int flags) {
    return received(next_recv(fd, buf, len, flags));
}

ssize_t recvfrom(int fd, void *buf, size_t len, int flags, struct sockaddr *from,
                 socklen_t *from_len) {
    return received(next_recvfrom(fd, buf, len, flags, from, from_len));
}

ssize_t send(int fd, const void *buf, size_t len, int flags) {
    sends++;
    return next_send(fd, buf, len, flags);
}

ssize_t sendto(int fd, const void *buf, size_t len, int flags, const struct sockaddr *to,
               socklen_t to_len) {
    sends++;
    return next_sendto(fd, buf, len, flags, to, to_len);
}

ssize_t sendmsg(int fd, const struct msghdr *msg, int flags) {
    sends++;
    return next_sendmsg(fd, msg, flags);
}

// Gióng waits with epoll_pwait2 through syscall(2).
long syscall(long n, long a, long b, long c, long d, long e, long f) {
    if (n == SYS_epoll_pwait2 || n == SYS_epoll_pwait || n == SYS_epoll_wait) waits++;
    return next_syscall(n, a, b, c, d, e, f);
}

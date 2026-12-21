/* trace.c: what a giong server sends, and when its event loop visits the kernel.
 *
 * cc -O2 -shared -fPIC -o trace.so trace.c -ldl
 * TRACE_OUT=trace.txt LD_PRELOAD=./trace.so bench-giong-http
 *
 * One line for each send (nanoseconds, descriptor, 0, 0, 0, result) and one for
 * each io_uring_enter or epoll wait (nanoseconds, -1, to_submit, min_complete,
 * flags in hex, result), written when the process ends (SIGTERM is enough).
 * turns.py reads two such files. The clock is read after the call returns.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <time.h>

#define CAP (1u << 22)
static struct event {
    unsigned long t;
    int fd, submit, min_complete, flags, ret;
} *events;
static unsigned long count;
static ssize_t (*real_send)(int, const void *, size_t, int);
static ssize_t (*real_sendmsg)(int, const struct msghdr *, int);
static long (*real_syscall)(long, long, long, long, long, long, long);

static void bye(int signal) {
    (void)signal;
    exit(0);
}

static inline void record(int fd, int submit, int min_complete, int flags, int ret) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    if (count < CAP) {
        struct event *e = &events[count++];
        e->t = ts.tv_sec * 1000000000ul + ts.tv_nsec;
        e->fd = fd;
        e->submit = submit;
        e->min_complete = min_complete;
        e->flags = flags;
        e->ret = ret;
    }
}

__attribute__((constructor)) static void start(void) {
    real_send = dlsym(RTLD_NEXT, "send");
    real_sendmsg = dlsym(RTLD_NEXT, "sendmsg");
    real_syscall = dlsym(RTLD_NEXT, "syscall");
    events = calloc(CAP, sizeof *events);
    signal(SIGTERM, bye);
}

__attribute__((destructor)) static void finish(void) {
    const char *path = getenv("TRACE_OUT");
    FILE *out = fopen(path ? path : "trace.txt", "w");
    if (!out)
        return;
    for (unsigned long i = 0; i < count; i++)
        fprintf(out, "%lu %d %d %d %x %d\n", events[i].t, events[i].fd, events[i].submit,
                events[i].min_complete, events[i].flags, events[i].ret);
    fclose(out);
}

ssize_t send(int fd, const void *buf, size_t len, int flags) {
    ssize_t r = real_send(fd, buf, len, flags);
    record(fd, 0, 0, 0, (int)r);
    return r;
}

ssize_t sendmsg(int fd, const struct msghdr *msg, int flags) {
    ssize_t r = real_sendmsg(fd, msg, flags);
    record(fd, 0, 0, 0, (int)r);
    return r;
}

long syscall(long nr, ...) {
    va_list ap;
    va_start(ap, nr);
    long a = va_arg(ap, long), b = va_arg(ap, long), c = va_arg(ap, long);
    long d = va_arg(ap, long), e = va_arg(ap, long), f = va_arg(ap, long);
    va_end(ap);
    long r = real_syscall(nr, a, b, c, d, e, f);
    if (nr == SYS_io_uring_enter)
        record(-1, (int)b, (int)c, (int)d, (int)r);
    else if (nr == SYS_epoll_pwait2 || nr == SYS_epoll_pwait)
        record(-1, 0, 0, 0, (int)r);
    return r;
}

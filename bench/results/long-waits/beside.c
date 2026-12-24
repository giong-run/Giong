// beside PORT IDLE BUSY RATE FROM TO: opens IDLE keep-alive connections to 127.0.0.1:PORT,
// one `GET /json` each, and leaves them silent. BUSY others then send RATE requests a second
// between them, evenly spread. Prints what those took from the moment each was due, a line
// for each 100 ms between FROM and TO seconds after the start: seconds, requests, p50, p99
// and the longest, in us. The client never sleeps.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <netinet/tcp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

static long now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000000000L + t.tv_nsec;
}

static int by_value(const void *a, const void *b) {
    long x = *(const long *)a, y = *(const long *)b;
    return (x > y) - (x < y);
}

static int client(int port, int i) {
    int fd = socket(AF_INET, SOCK_STREAM, 0), on = 1;
    // Several source addresses, so that the ports suffice.
    struct sockaddr_in from = {.sin_family = AF_INET};
    from.sin_addr.s_addr = htonl(0x7f000001 + i % 250);
    struct sockaddr_in to = {.sin_family = AF_INET, .sin_port = htons(port)};
    to.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (fd < 0 || bind(fd, (void *)&from, sizeof from) || connect(fd, (void *)&to, sizeof to)) {
        perror("connect");
        exit(1);
    }
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &on, sizeof on);
    return fd;
}

static const char request[] = "GET /json HTTP/1.1\r\nHost: x\r\n\r\n";
static const ssize_t len = sizeof request - 1;

static void ask(int fd) {
    if (write(fd, request, len) != len) {
        perror("write");
        exit(1);
    }
}

static void take(int fd) {
    char answer[4096];
    if (read(fd, answer, sizeof answer) <= 0) {
        fprintf(stderr, "a connection was closed\n");
        exit(1);
    }
}

// The value below which `share` of the `n` are.
static double at(const long *sorted, long n, double share) {
    return n ? sorted[(long)((n - 1) * share)] / 1e3 : 0;
}

int main(int argc, char **argv) {
    if (argc != 7) {
        fprintf(stderr, "usage: beside PORT IDLE BUSY RATE FROM TO\n");
        return 2;
    }
    int port = atoi(argv[1]), idle = atoi(argv[2]), busy = atoi(argv[3]);
    long rate = atol(argv[4]), from = atol(argv[5]), to = atol(argv[6]);
    const long start = now();
    for (int i = 0; i < idle; i++) {
        int fd = client(port, i);
        ask(fd);
        take(fd);
    }
    int ep = epoll_create1(0), *fd = malloc(busy * sizeof *fd);
    // When the request a connection waits for was due, and those due behind it.
    long room = rate * (to + 1), n = 0;
    long *due_at = calloc(busy, sizeof *due_at), *when = malloc(room * sizeof *when);
    long *took = malloc(room * sizeof *took), *some = malloc(room * sizeof *some);
    long *next = calloc(busy, sizeof *next);
    for (int i = 0; i < busy; i++) {
        fd[i] = client(port, i);
        struct epoll_event ev = {.events = EPOLLIN, .data.u32 = i};
        epoll_ctl(ep, EPOLL_CTL_ADD, fd[i], &ev);
    }
    const long begin = now(), end = start + to * 1000000000L;
    // Request k is due at begin + k / rate, on connection k % busy.
    for (int i = 0; i < busy; i++) next[i] = begin + i * 1000000000L / rate;
    const long step = busy * 1000000000L / rate;
    for (int i = 0;; i = (i + 1) % busy) {
        long t = now();
        if (t > end) break;
        if (!due_at[i] && next[i] <= t) {
            due_at[i] = next[i];
            next[i] += step;
            ask(fd[i]);
        }
        struct epoll_event ev[64];
        int m = epoll_wait(ep, ev, 64, 0);
        t = now();
        for (int j = 0; j < m; j++) {
            int c = ev[j].data.u32;
            take(fd[c]);
            if (due_at[c] >= start + from * 1000000000L && n < room) {
                when[n] = due_at[c] - start;
                took[n++] = t - due_at[c];
            }
            due_at[c] = 0;
        }
    }
    for (long s = from * 10; s < to * 10; s++) {
        long k = 0;
        for (long i = 0; i < n; i++)
            if (when[i] / 100000000L == s) some[k++] = took[i];
        qsort(some, k, sizeof *some, by_value);
        printf("%.1f,%ld,%.1f,%.1f,%.1f\n", s / 10., k, at(some, k, .5), at(some, k, .99),
               at(some, k, 1));
    }
}

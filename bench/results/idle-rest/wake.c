// wake PORT CONNS PERIOD_MS SECS: CONNS keep-alive connections to 127.0.0.1:PORT
// each send one `GET /json` every PERIOD_MS, evenly spread. Prints the latency
// percentiles after two periods of warm-up. A request due while the one before
// is unanswered is skipped and counted as late.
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

int main(int argc, char **argv) {
    if (argc != 5) {
        fprintf(stderr, "usage: wake PORT CONNS PERIOD_MS SECS\n");
        return 2;
    }
    int port = atoi(argv[1]), n = atoi(argv[2]);
    long period = atol(argv[3]) * 1000000L, run = atol(argv[4]) * 1000000000L;
    int *fd = malloc(n * sizeof *fd), ep = epoll_create1(0);
    long *sent = calloc(n, sizeof *sent), room = n * (run / period + 3), got = 0, late = 0;
    long *latency = malloc(room * sizeof *latency);
    for (int i = 0; i < n; i++) {
        fd[i] = client(port, i);
        struct epoll_event ev = {.events = EPOLLIN, .data.u32 = i};
        epoll_ctl(ep, EPOLL_CTL_ADD, fd[i], &ev);
    }
    const char *request = "GET /json HTTP/1.1\r\nHost: x\r\n\r\n";
    const ssize_t len = strlen(request);
    const long start = now(), end = start + run, warm = start + 2 * period;
    printf("start\n");
    fflush(stdout);
    for (long i = 0;;) {
        long t = now(), due = start + i * period / n;
        if (t > end) break;
        for (; due <= t; due = start + ++i * period / n, t = now()) {
            int c = i % n;
            if (sent[c]) {
                late++;
                continue;
            }
            sent[c] = t;
            if (write(fd[c], request, len) != len) {
                perror("write");
                return 1;
            }
        }
        struct timespec wait = {0, due > t ? due - t : 0};
        struct epoll_event ev[256];
        int m = epoll_pwait2(ep, ev, 256, &wait, NULL);
        long at = now();
        for (int j = 0; j < m; j++) {
            char answer[4096];
            int c = ev[j].data.u32;
            if (read(fd[c], answer, sizeof answer) <= 0) {
                fprintf(stderr, "a connection was closed\n");
                return 1;
            }
            if (sent[c] > warm && got < room) latency[got++] = at - sent[c];
            sent[c] = 0;
        }
    }
    qsort(latency, got, sizeof *latency, by_value);
    printf("%ld %ld %.1f %.1f %.1f\n", got, late, latency[got / 2] / 1e3,
           latency[got * 9 / 10] / 1e3, latency[got * 99 / 100] / 1e3);
}

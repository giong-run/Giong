// Closed-loop echo load: <threads> threads, each with <conns> connections, 64-byte messages, <secs> seconds.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <netinet/tcp.h>
#include <pthread.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>
static int port, conns, secs, msg = 64; static volatile int go = 1;
struct th { pthread_t t; int cpu; unsigned long long n; };
static void *run(void *p) {
    struct th *t = p; cpu_set_t set; CPU_ZERO(&set); CPU_SET(t->cpu, &set); sched_setaffinity(0, sizeof set, &set);
    int ep = epoll_create1(0), one = 1; char buf[4096]; memset(buf, 'x', sizeof buf);
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(port), .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    for (int i = 0; i < conns; i++) {
        int s = socket(AF_INET, SOCK_STREAM, 0);
        if (connect(s, (void *)&a, sizeof a)) { perror("connect"); exit(1); }
        setsockopt(s, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
        struct epoll_event e = {.events = EPOLLIN, .data.fd = s}; epoll_ctl(ep, EPOLL_CTL_ADD, s, &e);
        if (write(s, buf, msg) != msg) exit(1);
    }
    struct epoll_event evs[256];
    while (go) {
        int n = epoll_wait(ep, evs, 256, 100);
        for (int i = 0; i < n; i++) {
            int s = evs[i].data.fd; ssize_t r = read(s, buf, sizeof buf);
            if (r <= 0) continue;
            t->n++;
            if (write(s, buf, msg) != msg) exit(1);
        }
    }
    return 0;
}
int main(int argc, char **argv) {
    port = atoi(argv[1]); int nt = atoi(argv[2]); conns = atoi(argv[3]); secs = atoi(argv[4]);
    struct th ts[16];
    for (int i = 0; i < nt; i++) { ts[i].cpu = atoi(argv[5 + i]); ts[i].n = 0; pthread_create(&ts[i].t, 0, run, &ts[i]); }
    sleep(1); unsigned long long a = 0; for (int i = 0; i < nt; i++) a += ts[i].n;
    sleep(secs); unsigned long long b = 0; for (int i = 0; i < nt; i++) b += ts[i].n;
    go = 0; printf("%.0f\n", (double)(b - a) / secs);
    for (int i = 0; i < nt; i++) pthread_join(ts[i].t, 0);
    return 0;
}
